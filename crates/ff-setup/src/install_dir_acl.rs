//! Install-directory ACL enforcement.

use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_INVALID_SECURITY_DESCR, ERROR_SUCCESS,
};
use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
};

use crate::identifiers::AUTHORIZED_CLIENT_GROUP_NAME;
use crate::security_descriptors::{
    OwnedSecurityDescriptor, build_install_dir_security_descriptor, lookup_account_sid,
};
use crate::setup_result::SetupResult;
use crate::win32_util::path_to_wide_null;

/// Applies the protected install-directory DACL (Admin/System full access,
/// service, `FastFilesUsers` & `BUILTIN\Users` read+execute) to `install_dir_path`.
///
/// Files keep the ACL of the folder they were staged in when they are moved here, so this must run
/// after the files are in place, on an upgrade and on its rollback alike.
pub fn apply_install_directory_security(install_dir_path: &Path) -> SetupResult {
    let Some(client_group_sid) = lookup_account_sid(AUTHORIZED_CLIENT_GROUP_NAME) else {
        return SetupResult::from_last_error();
    };
    let Some(descriptor) = build_install_dir_security_descriptor(client_group_sid.as_psid()) else {
        return SetupResult::failure(ERROR_INVALID_PARAMETER);
    };
    apply_directory_dacl(install_dir_path, &descriptor)
}

/// Replaces the DACL of `directory` with the protected one in `descriptor`. Windows passes it on to
/// everything in the directory in place of what those files inherited before.
pub(crate) fn apply_directory_dacl(
    directory: &Path,
    descriptor: &OwnedSecurityDescriptor,
) -> SetupResult {
    let Some(dacl) = descriptor.dacl_ptr() else {
        return SetupResult::failure(ERROR_INVALID_SECURITY_DESCR);
    };

    let mut wide_path = path_to_wide_null(directory);
    // SAFETY: `wide_path` is NUL-terminated and `dacl` points into `descriptor`'s pinned ACL buffer.
    let result = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    if result != ERROR_SUCCESS {
        return SetupResult::failure(result);
    }
    SetupResult::ok()
}
