//! Self-directed staleness recovery via SHA-256 comparison of the running executable.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, ReadFile,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

use crate::win32_util::{Win32Handle, get_own_module_path};

type Sha256Digest = [u8; 32];

const K_STALENESS_CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
const K_STALE_BINARY_EXIT_CODE: u32 = 0xDEAD_DEAD;

static LOADED_HASH: OnceLock<Mutex<Option<Sha256Digest>>> = OnceLock::new();
static MONITOR_STATE: OnceLock<MonitorState> = OnceLock::new();

struct MonitorState {
    running: Mutex<bool>,
    cv: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
}

fn loaded_hash_slot() -> &'static Mutex<Option<Sha256Digest>> {
    LOADED_HASH.get_or_init(|| Mutex::new(None))
}

fn monitor_state() -> &'static MonitorState {
    MONITOR_STATE.get_or_init(|| MonitorState {
        running: Mutex::new(false),
        cv: Condvar::new(),
        thread: Mutex::new(None),
    })
}

/// Computes the SHA-256 digest of a regular file using shared read/write/delete access.
pub fn hash_file_sha256(path: &Path) -> Option<Sha256Digest> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated; `FILE_SHARE_*` allows an installer upgrade to replace the binary.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            windows_sys::Win32::Foundation::GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    let handle = Win32Handle::from_raw(raw)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let mut bytes_read: u32 = 0;
        // SAFETY: `handle` is open for read and `buffer` is writable.
        let ok = unsafe {
            ReadFile(
                handle.as_raw(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut bytes_read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read as usize]);
    }
    Some(hasher.finalize().into())
}

fn hash_current_module() -> Option<Sha256Digest> {
    let path = get_own_module_path()?;
    hash_file_sha256(&path)
}

fn terminate_abnormally() -> ! {
    // SAFETY: Deliberate abnormal termination (`0xDEADDEAD`) so SCM failure actions restart the service.
    unsafe {
        TerminateProcess(GetCurrentProcess(), K_STALE_BINARY_EXIT_CODE);
    }
    std::process::abort()
}

/// Captures the SHA-256 digest of the running executable at startup.
pub fn capture_loaded_binary_hash() {
    if let Some(digest) = hash_current_module() {
        *loaded_hash_slot().lock() = Some(digest);
    }
}

/// Compares the on-disk binary against the startup hash and exits via
/// `TerminateProcess(..., 0xDEADDEAD)` on mismatch.
pub fn check_staleness_now() {
    let expected = *loaded_hash_slot().lock();
    let Some(expected_digest) = expected else {
        return;
    };
    if let Some(current_digest) = hash_current_module()
        && current_digest != expected_digest
    {
        terminate_abnormally();
    }
}

/// Starts the 5-minute background staleness monitor thread.
pub fn start_staleness_monitor() {
    let state = monitor_state();
    let mut running = state.running.lock();
    if *running {
        return;
    }
    *running = true;
    drop(running);

    if let Ok(handle) = thread::Builder::new()
        .name("ff-staleness-monitor".to_owned())
        .spawn(|| {
            let state = monitor_state();
            let mut guard = state.running.lock();
            while *guard {
                let res = state.cv.wait_for(&mut guard, K_STALENESS_CHECK_INTERVAL);
                if !*guard {
                    break;
                }
                if res.timed_out() {
                    drop(guard);
                    check_staleness_now();
                    guard = state.running.lock();
                }
            }
        })
    {
        *state.thread.lock() = Some(handle);
    }
}

/// Signals and joins the staleness monitor thread on clean service stop.
pub fn stop_staleness_monitor() {
    let state = monitor_state();
    {
        let mut running = state.running.lock();
        *running = false;
    }
    state.cv.notify_all();
    if let Some(handle) = state.thread.lock().take() {
        let _ = handle.join();
    }
}
