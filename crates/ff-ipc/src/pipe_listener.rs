//! Hardened Windows named-pipe accept loop with squat protection,
//! remote-client rejection, bounded concurrency, and deterministic shutdown.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::Mutex;
use thiserror::Error;
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_DATA, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED,
    ERROR_SUCCESS, GetLastError, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorControl, GetSecurityDescriptorLength, IsValidSecurityDescriptor,
    MakeSelfRelativeSD, PSECURITY_DESCRIPTOR, SE_SELF_RELATIVE, SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::INFINITE;

use crate::handle::{EventGuard, OwnedHandle};

/// Default upper bound on concurrently active pipe connection callbacks.
pub const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 32;

const PIPE_BUFFER_SIZE: u32 = 64 * 1024;
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(50);
const MAX_RETRY_BACKOFF: Duration = Duration::from_millis(500);
const INSTANCE_PIPE_MODE: u32 =
    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

/// Errors returned by [`PipeListener`] startup.
#[derive(Debug, Error)]
pub enum PipeListenerError {
    #[error("pipe name must be non-empty and contain no interior NULs")]
    InvalidPipeName,
    #[error("pipe listener is already running")]
    AlreadyRunning,
    #[error("invalid security descriptor (Win32 error {0})")]
    InvalidSecurityDescriptor(u32),
    #[error("failed to create shutdown event (Win32 error {0})")]
    EventCreationFailed(u32),
    #[error("CreateNamedPipeW failed for first instance of {pipe_name} (Win32 error {error_code})")]
    FirstInstanceFailed { pipe_name: String, error_code: u32 },
    #[error("failed to spawn pipe accept thread: {0}")]
    ThreadSpawnFailed(#[from] std::io::Error),
}

/// Self-contained, `Send + Sync` copy of a caller's `SECURITY_ATTRIBUTES` using a
/// heap-owned, 8-byte-aligned self-relative `SECURITY_DESCRIPTOR` buffer.
#[derive(Clone)]
struct OwnedSecurityAttributes {
    sd_words: Vec<u64>,
    inherit_handle: i32,
}

impl OwnedSecurityAttributes {
    fn from_security_attributes(sa: &SECURITY_ATTRIBUTES) -> Result<Self, u32> {
        if sa.lpSecurityDescriptor.is_null() {
            return Ok(Self {
                sd_words: Vec::new(),
                inherit_handle: sa.bInheritHandle,
            });
        }

        let sd_ptr: PSECURITY_DESCRIPTOR = sa.lpSecurityDescriptor;
        // SAFETY: Caller passed a valid `SECURITY_ATTRIBUTES` with a non-null SD pointer.
        if unsafe { IsValidSecurityDescriptor(sd_ptr) } == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }

        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        // SAFETY: `sd_ptr` was just validated by `IsValidSecurityDescriptor`.
        if unsafe { GetSecurityDescriptorControl(sd_ptr, &raw mut control, &raw mut revision) } == 0
        {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }

        if (control & SE_SELF_RELATIVE) != 0 {
            // SAFETY: `sd_ptr` is a valid self-relative security descriptor.
            let len = unsafe { GetSecurityDescriptorLength(sd_ptr) } as usize;
            if len == 0 {
                return Err(ERROR_INVALID_DATA);
            }
            let mut words = vec![0u64; len.div_ceil(size_of::<u64>())];
            // SAFETY: `sd_ptr` has `len` readable bytes and `words` has at least `len`
            // writable bytes with 8-byte alignment.
            unsafe {
                ptr::copy_nonoverlapping(sd_ptr.cast::<u8>(), words.as_mut_ptr().cast::<u8>(), len);
            }
            return Ok(Self {
                sd_words: words,
                inherit_handle: sa.bInheritHandle,
            });
        }

        let mut needed: u32 = 0;
        // SAFETY: Querying required buffer length with null output buffer.
        unsafe {
            let _ = MakeSelfRelativeSD(sd_ptr, ptr::null_mut(), &raw mut needed);
        }
        if needed == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }

        let mut words = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
        // SAFETY: `words` holds at least `needed` bytes and is 8-byte aligned.
        if unsafe { MakeSelfRelativeSD(sd_ptr, words.as_mut_ptr().cast(), &raw mut needed) } == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }

        Ok(Self {
            sd_words: words,
            inherit_handle: sa.bInheritHandle,
        })
    }

    fn from_self_relative_sd_bytes(sd_bytes: &[u8]) -> Result<Self, u32> {
        if sd_bytes.is_empty() {
            return Err(ERROR_INVALID_DATA);
        }
        let mut words = vec![0u64; sd_bytes.len().div_ceil(size_of::<u64>())];
        // SAFETY: `words` is 8-byte aligned and at least `sd_bytes.len()` bytes long.
        unsafe {
            ptr::copy_nonoverlapping(
                sd_bytes.as_ptr(),
                words.as_mut_ptr().cast::<u8>(),
                sd_bytes.len(),
            );
        }
        let sd_ptr: PSECURITY_DESCRIPTOR = words.as_mut_ptr().cast();
        // SAFETY: `sd_ptr` points to our owned buffer of `sd_bytes.len()` bytes.
        if unsafe { IsValidSecurityDescriptor(sd_ptr) } == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }
        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        // SAFETY: `sd_ptr` passed `IsValidSecurityDescriptor`.
        if unsafe { GetSecurityDescriptorControl(sd_ptr, &raw mut control, &raw mut revision) } == 0
        {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }
        if (control & SE_SELF_RELATIVE) == 0 {
            return Err(ERROR_INVALID_DATA);
        }
        // SAFETY: `sd_ptr` is a valid self-relative security descriptor.
        let required_len = unsafe { GetSecurityDescriptorLength(sd_ptr) } as usize;
        if required_len == 0 || required_len > sd_bytes.len() {
            return Err(ERROR_INVALID_DATA);
        }
        Ok(Self {
            sd_words: words,
            inherit_handle: 0,
        })
    }

    fn with_security_attributes<R>(&self, f: impl FnOnce(*const SECURITY_ATTRIBUTES) -> R) -> R {
        let sd_ptr = if self.sd_words.is_empty() {
            ptr::null_mut()
        } else {
            self.sd_words.as_ptr().cast_mut().cast()
        };
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: self.inherit_handle,
        };
        f(&raw const sa)
    }
}

struct ConnectionThread {
    handle: JoinHandle<()>,
    finished: Arc<AtomicBool>,
}

#[derive(Default)]
struct ConnectionRegistry {
    handles: Vec<Arc<OwnedHandle>>,
    threads: Vec<ConnectionThread>,
}

struct ListenerShared {
    running: AtomicBool,
    pending_instance: Mutex<Option<Arc<OwnedHandle>>>,
    connections: Mutex<ConnectionRegistry>,
    last_create_mode: AtomicU32,
}

impl ListenerShared {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            pending_instance: Mutex::new(None),
            connections: Mutex::new(ConnectionRegistry::default()),
            last_create_mode: AtomicU32::new(0),
        }
    }
}

type ConnectCallback = Arc<dyn Fn(OwnedHandle, Arc<EventGuard>) + Send + Sync + 'static>;

/// Owns a Win32 named-pipe accept loop and deterministic cancellation/join lifecycle.
pub struct PipeListener {
    shutdown_event: Mutex<Option<Arc<EventGuard>>>,
    shared: Arc<ListenerShared>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    lifecycle_mutex: Mutex<()>,
}

impl Default for PipeListener {
    fn default() -> Self {
        Self::new()
    }
}

impl PipeListener {
    /// Default upper bound on concurrent client connections (`32`).
    pub const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = DEFAULT_MAX_CONCURRENT_CONNECTIONS;

    /// Creates an idle [`PipeListener`] and eagerly allocates its manual-reset shutdown event.
    #[must_use]
    pub fn new() -> Self {
        let shutdown_event = EventGuard::new_manual_reset(false).ok().map(Arc::new);
        Self {
            shutdown_event: Mutex::new(shutdown_event),
            shared: Arc::new(ListenerShared::new()),
            accept_thread: Mutex::new(None),
            lifecycle_mutex: Mutex::new(()),
        }
    }

    /// Returns a clone of the manual-reset shutdown event guard signaled by [`Self::stop`].
    #[must_use]
    pub fn shutdown_signal(&self) -> Option<Arc<EventGuard>> {
        self.shutdown_event.lock().clone()
    }

    /// Returns the raw manual-reset shutdown event handle, if created.
    #[must_use]
    pub fn shutdown_event_handle(&self) -> Option<windows_sys::Win32::Foundation::HANDLE> {
        self.shutdown_event.lock().as_ref().map(|ev| ev.as_raw())
    }

    /// Returns the exact `dwPipeMode` passed to the most recent `CreateNamedPipeW` call.
    #[must_use]
    pub fn last_create_mode(&self) -> u32 {
        self.shared.last_create_mode.load(Ordering::Relaxed)
    }

    /// Starts accepting connections on `pipe_name` using `DEFAULT_MAX_CONCURRENT_CONNECTIONS`.
    ///
    /// Instance 0 is always created with `FILE_FLAG_FIRST_PIPE_INSTANCE` (squat protection)
    /// and every instance specifies `PIPE_REJECT_REMOTE_CLIENTS`.
    pub fn start<F>(
        &self,
        pipe_name: &str,
        security_attributes: Option<&SECURITY_ATTRIBUTES>,
        on_connect: F,
    ) -> Result<(), PipeListenerError>
    where
        F: Fn(OwnedHandle) + Send + Sync + 'static,
    {
        self.start_with_limit(
            pipe_name,
            security_attributes,
            DEFAULT_MAX_CONCURRENT_CONNECTIONS,
            on_connect,
        )
    }

    /// Starts accepting connections on `pipe_name` with an explicit concurrent connection limit.
    pub fn start_with_limit<F>(
        &self,
        pipe_name: &str,
        security_attributes: Option<&SECURITY_ATTRIBUTES>,
        max_concurrent_connections: usize,
        on_connect: F,
    ) -> Result<(), PipeListenerError>
    where
        F: Fn(OwnedHandle) + Send + Sync + 'static,
    {
        self.start_with_shutdown(
            pipe_name,
            security_attributes,
            max_concurrent_connections,
            move |pipe, _shutdown| on_connect(pipe),
        )
    }

    /// Starts accepting connections, passing both the accepted [`OwnedHandle`] and the
    /// listener's manual-reset shutdown [`EventGuard`] to each connection callback.
    pub fn start_with_shutdown<F>(
        &self,
        pipe_name: &str,
        security_attributes: Option<&SECURITY_ATTRIBUTES>,
        max_concurrent_connections: usize,
        on_connect: F,
    ) -> Result<(), PipeListenerError>
    where
        F: Fn(OwnedHandle, Arc<EventGuard>) + Send + Sync + 'static,
    {
        let owned_sa = security_attributes
            .map(OwnedSecurityAttributes::from_security_attributes)
            .transpose()
            .map_err(PipeListenerError::InvalidSecurityDescriptor)?;

        self.start_internal(
            pipe_name,
            owned_sa,
            max_concurrent_connections,
            Arc::new(on_connect),
        )
    }

    /// Starts accepting connections using caller-supplied self-relative `SECURITY_DESCRIPTOR` bytes.
    pub fn start_with_sd_bytes<F>(
        &self,
        pipe_name: &str,
        self_relative_sd: Option<&[u8]>,
        max_concurrent_connections: usize,
        on_connect: F,
    ) -> Result<(), PipeListenerError>
    where
        F: Fn(OwnedHandle, Arc<EventGuard>) + Send + Sync + 'static,
    {
        let owned_sa = self_relative_sd
            .map(OwnedSecurityAttributes::from_self_relative_sd_bytes)
            .transpose()
            .map_err(PipeListenerError::InvalidSecurityDescriptor)?;

        self.start_internal(
            pipe_name,
            owned_sa,
            max_concurrent_connections,
            Arc::new(on_connect),
        )
    }

    fn start_internal(
        &self,
        pipe_name: &str,
        owned_sa: Option<OwnedSecurityAttributes>,
        max_concurrent_connections: usize,
        on_connect: ConnectCallback,
    ) -> Result<(), PipeListenerError> {
        let _lifecycle = self.lifecycle_mutex.lock();
        if self.shared.running.load(Ordering::Acquire) || self.accept_thread.lock().is_some() {
            return Err(PipeListenerError::AlreadyRunning);
        }

        let pipe_name_wide =
            encode_wide_nul(pipe_name).ok_or(PipeListenerError::InvalidPipeName)?;

        let shutdown_event = {
            let mut guard = self.shutdown_event.lock();
            if let Some(existing) = guard.as_ref() {
                if let Err(err) = existing.reset() {
                    return Err(PipeListenerError::EventCreationFailed(err));
                }
                Arc::clone(existing)
            } else {
                let created = Arc::new(
                    EventGuard::new_manual_reset(false)
                        .map_err(PipeListenerError::EventCreationFailed)?,
                );
                *guard = Some(Arc::clone(&created));
                created
            }
        };

        let first_instance = create_instance(
            &pipe_name_wide,
            owned_sa.as_ref(),
            &self.shared.last_create_mode,
            true,
        )
        .map_err(|error_code| {
            eprintln!(
                "FastFiles: CreateNamedPipeW failed for {pipe_name} (error {error_code}) -- refusing to start"
            );
            PipeListenerError::FirstInstanceFailed {
                pipe_name: pipe_name.to_owned(),
                error_code,
            }
        })?;

        self.shared.running.store(true, Ordering::Release);

        let shared = Arc::clone(&self.shared);
        let pipe_name_owned = pipe_name.to_owned();
        let thread_result = thread::Builder::new()
            .name("ff-pipe-accept".to_owned())
            .spawn(move || {
                run_accept_loop(
                    shared,
                    pipe_name_owned,
                    pipe_name_wide,
                    owned_sa,
                    shutdown_event,
                    first_instance,
                    max_concurrent_connections,
                    on_connect,
                );
            });

        match thread_result {
            Ok(handle) => {
                *self.accept_thread.lock() = Some(handle);
                Ok(())
            }
            Err(err) => {
                self.shared.running.store(false, Ordering::Release);
                Err(PipeListenerError::ThreadSpawnFailed(err))
            }
        }
    }

    /// Signals `shutdown_event`, cancels pending accept and active connection I/O,
    /// and joins the accept thread plus every connection worker before returning.
    pub fn stop(&self) {
        let _lifecycle = self.lifecycle_mutex.lock();
        let _was_running = self.shared.running.swap(false, Ordering::SeqCst);

        if let Some(ev) = self.shutdown_event.lock().as_ref() {
            let _ = ev.set();
        }

        let pending = self.shared.pending_instance.lock().clone();
        if let Some(pending_handle) = pending {
            // SAFETY: `pending_handle` is a valid `OwnedHandle` retained by `Arc` during `CancelIoEx`.
            unsafe {
                let _ = CancelIoEx(pending_handle.as_raw(), ptr::null());
            }
        }

        let accept_handle = self.accept_thread.lock().take();
        if let Some(handle) = accept_handle {
            let _ = handle.join();
        }

        let active_handles = {
            let guard = self.shared.connections.lock();
            guard.handles.clone()
        };
        for conn in active_handles {
            // SAFETY: `conn` is a valid duplicated `OwnedHandle` kept alive by `Arc` across `CancelIoEx`.
            unsafe {
                let _ = CancelIoEx(conn.as_raw(), ptr::null());
            }
        }

        join_connection_threads(&self.shared.connections);
    }

    #[cfg(feature = "ipc-testing")]
    /// Returns the number of tracked connection worker threads (testing helper).
    #[must_use]
    pub fn connection_thread_count_for_testing(&self) -> usize {
        self.shared.connections.lock().threads.len()
    }

    #[cfg(feature = "ipc-testing")]
    /// Returns the last `dwPipeMode` passed to `CreateNamedPipeW` (testing helper).
    #[must_use]
    pub fn last_create_mode_for_testing(&self) -> u32 {
        self.last_create_mode()
    }
}

impl Drop for PipeListener {
    fn drop(&mut self) {
        self.stop();
    }
}

fn encode_wide_nul(s: &str) -> Option<Vec<u16>> {
    if s.is_empty() || s.contains('\0') {
        return None;
    }
    let mut wide: Vec<u16> = OsStr::new(s).encode_wide().collect();
    wide.push(0);
    Some(wide)
}

fn create_instance(
    pipe_name_wide: &[u16],
    security_attrs: Option<&OwnedSecurityAttributes>,
    last_create_mode: &AtomicU32,
    is_first_instance: bool,
) -> Result<OwnedHandle, u32> {
    let open_mode = PIPE_ACCESS_DUPLEX
        | FILE_FLAG_OVERLAPPED
        | if is_first_instance {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };

    // Every instance enforces PIPE_REJECT_REMOTE_CLIENTS with no fallback.
    last_create_mode.store(INSTANCE_PIPE_MODE, Ordering::Relaxed);

    let invoke_create =
        |sa_ptr: *const SECURITY_ATTRIBUTES| -> windows_sys::Win32::Foundation::HANDLE {
            // SAFETY: `pipe_name_wide` is NUL-terminated UTF-16 and `sa_ptr` is either null or
            // points to a valid `SECURITY_ATTRIBUTES` with an 8-byte-aligned self-relative SD.
            unsafe {
                CreateNamedPipeW(
                    pipe_name_wide.as_ptr(),
                    open_mode,
                    INSTANCE_PIPE_MODE,
                    PIPE_UNLIMITED_INSTANCES,
                    PIPE_BUFFER_SIZE,
                    PIPE_BUFFER_SIZE,
                    0,
                    sa_ptr,
                )
            }
        };

    let raw = match security_attrs {
        Some(sa) => sa.with_security_attributes(invoke_create),
        None => invoke_create(ptr::null()),
    };

    // SAFETY: `CreateNamedPipeW` returns a newly created handle or `INVALID_HANDLE_VALUE`.
    unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(|| {
        // SAFETY: `GetLastError` reads the calling thread's last-error slot.
        unsafe { GetLastError() }
    })
}

fn acquire_replacement_instance(
    shared: &ListenerShared,
    pipe_name_display: &str,
    pipe_name_wide: &[u16],
    security_attrs: Option<&OwnedSecurityAttributes>,
    shutdown_event: &EventGuard,
) -> Option<OwnedHandle> {
    let mut backoff = INITIAL_RETRY_BACKOFF;
    while shared.running.load(Ordering::Acquire) {
        match create_instance(
            pipe_name_wide,
            security_attrs,
            &shared.last_create_mode,
            false,
        ) {
            Ok(handle) => return Some(handle),
            Err(err) => {
                eprintln!(
                    "FastFiles: CreateNamedPipeW replacement failed for {pipe_name_display} (error {err}) -- retrying"
                );
            }
        }
        let wait_ms = backoff.as_millis().min(u128::from(u32::MAX)) as u32;
        if shutdown_event.wait(wait_ms) == WAIT_OBJECT_0 {
            break;
        }
        backoff = (backoff * 2).min(MAX_RETRY_BACKOFF);
    }
    None
}

fn reap_finished_connection_threads(registry: &Mutex<ConnectionRegistry>) {
    let mut to_join = Vec::new();
    {
        let mut guard = registry.lock();
        let mut idx = 0;
        while idx < guard.threads.len() {
            if guard.threads[idx].finished.load(Ordering::Acquire) {
                let entry = guard.threads.swap_remove(idx);
                to_join.push(entry.handle);
            } else {
                idx += 1;
            }
        }
    }
    for handle in to_join {
        let _ = handle.join();
    }
}

fn join_connection_threads(registry: &Mutex<ConnectionRegistry>) {
    let threads = {
        let mut guard = registry.lock();
        std::mem::take(&mut guard.threads)
    };
    for entry in threads {
        let _ = entry.handle.join();
    }
}

fn disconnect_and_drop(pipe: OwnedHandle) {
    // SAFETY: `pipe` is a valid server-side named pipe handle owned solely here.
    unsafe {
        let _ = DisconnectNamedPipe(pipe.as_raw());
    }
    drop(pipe);
}

#[allow(clippy::too_many_arguments)]
fn run_accept_loop(
    shared: Arc<ListenerShared>,
    pipe_name_display: String,
    pipe_name_wide: Vec<u16>,
    security_attrs: Option<OwnedSecurityAttributes>,
    shutdown_event: Arc<EventGuard>,
    first_instance: OwnedHandle,
    max_concurrent_connections: usize,
    on_connect: ConnectCallback,
) {
    let mut current_instance = Arc::new(first_instance);

    while shared.running.load(Ordering::Acquire) {
        let connect_event = match EventGuard::new_manual_reset(false) {
            Ok(ev) => ev,
            Err(_) => {
                if shutdown_event.wait(100) == WAIT_OBJECT_0 {
                    break;
                }
                continue;
            }
        };

        // SAFETY: All-zeroes is valid initial state for Win32 `OVERLAPPED`.
        let mut connect_overlapped: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        connect_overlapped.hEvent = connect_event.as_raw();

        let mut connected = false;
        let mut error = ERROR_OPERATION_ABORTED;
        let mut initiated = false;

        {
            let mut pending_guard = shared.pending_instance.lock();
            if shared.running.load(Ordering::Acquire) {
                *pending_guard = Some(Arc::clone(&current_instance));
                // SAFETY: `current_instance` is an overlapped named pipe handle and
                // `connect_overlapped` stays pinned on the heap until `connect_event` signals.
                let ok = unsafe {
                    ConnectNamedPipe(current_instance.as_raw(), &raw mut *connect_overlapped)
                };
                if ok != 0 {
                    connected = true;
                    error = ERROR_SUCCESS;
                } else {
                    // SAFETY: `GetLastError` reads the calling thread's last-error slot.
                    error = unsafe { GetLastError() };
                }
                initiated = true;
            }
        }

        if !initiated {
            break;
        }

        if !connected && error == ERROR_IO_PENDING {
            let wait_res = connect_event.wait(INFINITE);
            if wait_res == WAIT_OBJECT_0 {
                let mut ignored: u32 = 0;
                // SAFETY: `connect_event` signaled, so `connect_overlapped` is complete.
                let gor_ok = unsafe {
                    GetOverlappedResult(
                        current_instance.as_raw(),
                        &raw const *connect_overlapped,
                        &raw mut ignored,
                        0,
                    )
                };
                if gor_ok != 0 {
                    connected = true;
                    error = ERROR_SUCCESS;
                } else {
                    // SAFETY: `GetLastError` reads the calling thread's last-error slot.
                    error = unsafe { GetLastError() };
                }
            } else {
                // SAFETY: Cancel any still-pending `ConnectNamedPipe` and wait before dropping
                // `connect_overlapped`.
                unsafe {
                    let _ = CancelIoEx(current_instance.as_raw(), &raw const *connect_overlapped);
                }
                let _ = connect_event.wait(250);
                error = ERROR_OPERATION_ABORTED;
            }
        }

        {
            let mut pending_guard = shared.pending_instance.lock();
            if pending_guard
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(p, &current_instance))
            {
                *pending_guard = None;
            }
        }

        if !shared.running.load(Ordering::Acquire) {
            break;
        }

        if !connected && error != ERROR_PIPE_CONNECTED {
            current_instance = match acquire_replacement_instance(
                &shared,
                &pipe_name_display,
                &pipe_name_wide,
                security_attrs.as_ref(),
                &shutdown_event,
            ) {
                Some(inst) => Arc::new(inst),
                None => break,
            };
            continue;
        }

        let accepted_connection = match Arc::try_unwrap(current_instance) {
            Ok(owned) => owned,
            Err(_) => break,
        };

        reap_finished_connection_threads(&shared.connections);

        let at_capacity = if max_concurrent_connections > 0 {
            shared.connections.lock().handles.len() >= max_concurrent_connections
        } else {
            false
        };

        if at_capacity {
            disconnect_and_drop(accepted_connection);
            current_instance = match acquire_replacement_instance(
                &shared,
                &pipe_name_display,
                &pipe_name_wide,
                security_attrs.as_ref(),
                &shutdown_event,
            ) {
                Some(inst) => Arc::new(inst),
                None => break,
            };
            continue;
        }

        let Ok(cancellation) = accepted_connection.duplicate_same_access().map(Arc::new) else {
            drop(accepted_connection);
            current_instance = match acquire_replacement_instance(
                &shared,
                &pipe_name_display,
                &pipe_name_wide,
                security_attrs.as_ref(),
                &shutdown_event,
            ) {
                Some(inst) => Arc::new(inst),
                None => break,
            };
            continue;
        };

        let finished = Arc::new(AtomicBool::new(false));
        let callback = Arc::clone(&on_connect);
        let shared_for_worker = Arc::clone(&shared);
        let cancellation_for_worker = Arc::clone(&cancellation);
        let finished_for_worker = Arc::clone(&finished);
        let shutdown_for_worker = Arc::clone(&shutdown_event);

        // Register cancellation handle before spawning so `stop()` cannot miss it.
        shared
            .connections
            .lock()
            .handles
            .push(Arc::clone(&cancellation));

        // Note: `accepted_connection` must only be moved into the worker if spawn succeeds,
        // or disconnected & dropped if spawn fails. Wrap in `Option` inside an Arc/Slot? Even
        // simpler: `accepted_connection` is `Send`, and if `spawn` fails we cannot recover it
        // from a moved `FnOnce` closure, so duplicate or wait — `std::thread::Builder::spawn`
        // consumes the closure on failure. Wait: instead, we only lose `accepted_connection` if
        // spawn fails? No! If we put `accepted_connection` in `Arc<Mutex<Option<OwnedHandle>>>`,
        // on spawn failure we `take()` it and call `disconnect_and_drop`!
        let accepted_slot = Arc::new(Mutex::new(Some(accepted_connection)));
        let accepted_for_worker = Arc::clone(&accepted_slot);

        let spawn_result = thread::Builder::new()
            .name("ff-pipe-conn".to_owned())
            .spawn(move || {
                let pipe = accepted_for_worker.lock().take();
                if let Some(pipe_handle) = pipe {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        callback(pipe_handle, shutdown_for_worker);
                    }));
                }

                {
                    let mut guard = shared_for_worker.connections.lock();
                    if let Some(pos) = guard
                        .handles
                        .iter()
                        .position(|h| Arc::ptr_eq(h, &cancellation_for_worker))
                    {
                        guard.handles.swap_remove(pos);
                    }
                }
                finished_for_worker.store(true, Ordering::Release);
            });

        match spawn_result {
            Ok(handle) => {
                shared
                    .connections
                    .lock()
                    .threads
                    .push(ConnectionThread { handle, finished });
            }
            Err(_) => {
                {
                    let mut guard = shared.connections.lock();
                    if let Some(pos) = guard
                        .handles
                        .iter()
                        .position(|h| Arc::ptr_eq(h, &cancellation))
                    {
                        guard.handles.swap_remove(pos);
                    }
                }
                if let Some(pipe_handle) = accepted_slot.lock().take() {
                    disconnect_and_drop(pipe_handle);
                }
            }
        }

        current_instance = match acquire_replacement_instance(
            &shared,
            &pipe_name_display,
            &pipe_name_wide,
            security_attrs.as_ref(),
            &shutdown_event,
        ) {
            Some(inst) => Arc::new(inst),
            None => break,
        };
    }

    // `INVALID_HANDLE_VALUE` reference ensures the import remains exercised even if unused elsewhere.
    let _ = INVALID_HANDLE_VALUE;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    };

    use crate::pipe_framing::{
        FrameReadStatus, read_frame_overlapped, read_frame_overlapped_detailed,
        write_frame_overlapped,
    };

    static LISTENER_SEQ: AtomicU64 = AtomicU64::new(1);

    fn unique_pipe_name(tag: &str) -> String {
        let seq = LISTENER_SEQ.fetch_add(1, Ordering::Relaxed);
        format!(
            r"\\.\pipe\FastFiles.ListenerTest.{tag}.{}.{seq}",
            std::process::id()
        )
    }

    fn connect_overlapped(pipe_name: &str) -> Option<OwnedHandle> {
        let wide = encode_wide_nul(pipe_name)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: `wide` is NUL-terminated UTF-16 and arguments match `CreateFileW` Win32 ABI.
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                    ptr::null_mut(),
                )
            };
            // SAFETY: `CreateFileW` returned a newly opened client pipe handle or `INVALID_HANDLE_VALUE`.
            if let Some(handle) = unsafe { OwnedHandle::from_raw(raw) } {
                return Some(handle);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn first_instance_squat_fails_and_rejects_remote_clients() {
        let name = unique_pipe_name("squat");
        let listener1 = PipeListener::new();
        listener1
            .start(&name, None, |_pipe| {})
            .expect("first listener must start");

        assert_ne!(
            listener1.last_create_mode() & PIPE_REJECT_REMOTE_CLIENTS,
            0,
            "PIPE_REJECT_REMOTE_CLIENTS must be set"
        );

        let squatter = PipeListener::new();
        let err = squatter
            .start(&name, None, |_pipe| {})
            .expect_err("squatter must fail loudly");
        assert!(matches!(err, PipeListenerError::FirstInstanceFailed { .. }));

        listener1.stop();
    }

    #[test]
    fn stop_wakes_infinite_overlapped_reader_and_joins() {
        let name = unique_pipe_name("stop_wake");
        let (connected_tx, connected_rx) = std::sync::mpsc::channel();
        let (status_tx, status_rx) = std::sync::mpsc::channel();
        let listener = PipeListener::new();

        listener
            .start_with_shutdown(&name, None, 4, move |pipe, shutdown| {
                let _ = connected_tx.send(());
                let (status, _) = read_frame_overlapped_detailed(&pipe, Some(&shutdown), None);
                let _ = status_tx.send(status);
            })
            .expect("listener failed to start");

        let _client = connect_overlapped(&name).expect("client connect");
        connected_rx.recv().expect("server accepted");

        let start = Instant::now();
        listener.stop();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stop() must wake infinite reader promptly"
        );
        assert_eq!(
            status_rx.recv().expect("status"),
            FrameReadStatus::Cancelled
        );
    }

    #[test]
    fn callback_panic_is_isolated() {
        let name = unique_pipe_name("panic_isolation");
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_cb = Arc::clone(&counter);
        let listener = PipeListener::new();

        listener
            .start_with_shutdown(&name, None, 4, move |pipe, shutdown| {
                let call_idx = counter_cb.fetch_add(1, Ordering::SeqCst);
                if call_idx == 0 {
                    panic!("simulated connection callback panic");
                }
                let deadline = Some(Instant::now() + Duration::from_secs(5));
                if let Some(frame) = read_frame_overlapped(&pipe, Some(&shutdown), deadline) {
                    let _ = write_frame_overlapped(
                        &pipe,
                        frame.header.message_type,
                        &frame.payload,
                        Some(&shutdown),
                        deadline,
                    );
                }
            })
            .expect("listener start");

        // First client hits panicking callback; pipe closes cleanly.
        {
            let client1 = connect_overlapped(&name).expect("client1");
            let deadline = Some(Instant::now() + Duration::from_secs(2));
            let _ = write_frame_overlapped(&client1, 12, b"hi", None, deadline);
            let reply = read_frame_overlapped(&client1, None, deadline);
            assert!(reply.is_none());
        }

        // Second client succeeds normally on the same listener.
        {
            let client2 = connect_overlapped(&name).expect("client2");
            let deadline = Some(Instant::now() + Duration::from_secs(5));
            assert!(write_frame_overlapped(&client2, 12, b"ok", None, deadline));
            let reply = read_frame_overlapped(&client2, None, deadline).expect("echo reply");
            assert_eq!(reply.payload, b"ok");
        }

        listener.stop();
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn max_concurrent_connections_enforced() {
        let name = unique_pipe_name("cap");
        let active = Arc::new(AtomicUsize::new(0));
        let active_cb = Arc::clone(&active);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let listener = PipeListener::new();

        listener
            .start_with_shutdown(&name, None, 2, move |_pipe, shutdown| {
                active_cb.fetch_add(1, Ordering::SeqCst);
                let _ = entered_tx.send(());
                let _ = shutdown.wait(5000);
            })
            .expect("listener start");

        let _c1 = connect_overlapped(&name).expect("c1");
        entered_rx.recv().expect("c1 entered");
        let _c2 = connect_overlapped(&name).expect("c2");
        entered_rx.recv().expect("c2 entered");

        // 3rd client should be disconnected immediately because capacity == 2.
        let c3 = connect_overlapped(&name).expect("c3");
        let (status, _) = read_frame_overlapped_detailed(
            &c3,
            None,
            Some(Instant::now() + Duration::from_secs(2)),
        );
        assert_eq!(status, FrameReadStatus::Disconnected);
        assert_eq!(active.load(Ordering::SeqCst), 2);

        listener.stop();
    }
}
