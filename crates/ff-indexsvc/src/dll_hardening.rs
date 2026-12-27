//! DLL search-path hardening for `FastFilesIndexSvc`.

use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};

/// Restricts default DLL search directories to `System32` and the application directory.
/// Must be called as the very first action in `main()` and `ServiceMain()`.
pub fn harden_dll_search_path() {
    // SAFETY: `SetDefaultDllDirectories` takes only bitmask flags and has no pointer preconditions.
    unsafe {
        let _ = SetDefaultDllDirectories(
            LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
        );
    }
}
