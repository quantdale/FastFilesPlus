//! Verified randomized non-reparse scratch directory creation for elevated installs.

use std::path::PathBuf;

use ff_setup::hardened_directory::ensure_hardened_directory;
use ff_setup::security_descriptors::build_admin_or_system_security_descriptor;
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Com::CoCreateGuid;
use windows_sys::core::GUID;

use crate::win32_util::{path_to_wide_null, program_data_dir};

/// Creates a randomized per-run scratch directory under
/// `%ProgramData%\FastFiles\InstallScratch\<32-hex-GUID>` with admin-only owner/DACL
/// and verifies it is not a reparse point before returning.
pub fn create_verified_scratch_directory() -> Option<PathBuf> {
    let program_data = program_data_dir()?;
    let fast_files_dir = program_data.join("FastFiles");
    let base_dir = fast_files_dir.join("InstallScratch");

    if !ensure_hardened_directory(&fast_files_dir, true) {
        return None;
    }
    if !ensure_hardened_directory(&base_dir, true) {
        return None;
    }

    let descriptor = build_admin_or_system_security_descriptor()?;
    let sa = descriptor.as_security_attributes();

    let mut guid = GUID::from_u128(0);
    // SAFETY: `guid` is a valid mutable `GUID` pointer.
    if unsafe { CoCreateGuid(&mut guid) } < 0 {
        return None;
    }
    let guid_text = format!(
        "{:08X}{:04X}{:04X}{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        guid.data1,
        guid.data2,
        guid.data3,
        guid.data4[0],
        guid.data4[1],
        guid.data4[2],
        guid.data4[3],
        guid.data4[4],
        guid.data4[5],
        guid.data4[6],
        guid.data4[7],
    );

    let scratch_path = base_dir.join(guid_text);
    let wide = path_to_wide_null(&scratch_path);
    // SAFETY: `wide` is NUL-terminated and `sa` points to a valid `SECURITY_ATTRIBUTES`.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &sa) } == 0 {
        return None;
    }

    if !ensure_hardened_directory(&scratch_path, true) {
        return None;
    }

    Some(scratch_path)
}
