//! `FastFilesUsers` local group creation, membership management, and live query.

use windows_sys::Win32::Foundation::{
    ERROR_ALIAS_EXISTS, ERROR_INVALID_PARAMETER, ERROR_MEMBER_IN_ALIAS,
};
use windows_sys::Win32::NetworkManagement::NetManagement::{
    LOCALGROUP_INFO_1, LOCALGROUP_MEMBERS_INFO_1, LOCALGROUP_MEMBERS_INFO_3, MAX_PREFERRED_LENGTH,
    NERR_GroupExists, NERR_GroupNotFound, NERR_Success, NERR_UserInGroup, NetApiBufferFree,
    NetLocalGroupAdd, NetLocalGroupAddMembers, NetLocalGroupDel, NetLocalGroupGetMembers,
};
use windows_sys::Win32::Security::{CheckTokenMembership, EqualSid, PSID};

use crate::identifiers::AUTHORIZED_CLIENT_GROUP_NAME;
use crate::security_descriptors::{OwnedSid, lookup_account_sid};
use crate::setup_result::SetupResult;
use crate::win32_util::to_wide_null;

/// RAII guard for NetAPI buffers freed with `NetApiBufferFree`.
struct NetApiBufferGuard(*mut u8);

impl Drop for NetApiBufferGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `NetLocalGroupGetMembers`.
            unsafe {
                NetApiBufferFree(self.0 as *const core::ffi::c_void);
            }
        }
    }
}

fn create_group_if_missing() -> SetupResult {
    let mut group_name = to_wide_null(AUTHORIZED_CLIENT_GROUP_NAME);
    let mut comment =
        to_wide_null("FastFiles: authorized to reach FastFilesIndexSvc's privileged pipes.");
    let info = LOCALGROUP_INFO_1 {
        lgrpi1_name: group_name.as_mut_ptr(),
        lgrpi1_comment: comment.as_mut_ptr(),
    };
    let mut parm_err = 0u32;
    // SAFETY: `info` points to valid NUL-terminated UTF-16 buffers for the duration of the call.
    let status = unsafe {
        NetLocalGroupAdd(
            std::ptr::null(),
            1,
            (&raw const info) as *const u8,
            &mut parm_err,
        )
    };
    if status != NERR_Success && status != NERR_GroupExists && status != ERROR_ALIAS_EXISTS {
        return SetupResult::failure(status);
    }
    SetupResult::ok()
}

/// Creates the `FastFilesUsers` local group (idempotent) and adds `user_name` to it.
pub fn create_authorized_client_group_and_add_user(user_name: &str) -> SetupResult {
    if user_name.is_empty() {
        return SetupResult::failure(ERROR_INVALID_PARAMETER);
    }
    let created = create_group_if_missing();
    if !created.success {
        return created;
    }

    let group_name = to_wide_null(AUTHORIZED_CLIENT_GROUP_NAME);
    let mut domain_and_name = to_wide_null(user_name);
    let member = LOCALGROUP_MEMBERS_INFO_3 {
        lgrmi3_domainandname: domain_and_name.as_mut_ptr(),
    };
    // SAFETY: `group_name` and `member` point to valid NUL-terminated UTF-16 strings.
    let status = unsafe {
        NetLocalGroupAddMembers(
            std::ptr::null(),
            group_name.as_ptr(),
            3,
            (&raw const member) as *const u8,
            1,
        )
    };
    if status != NERR_Success && status != ERROR_MEMBER_IN_ALIAS && status != NERR_UserInGroup {
        return SetupResult::failure(status);
    }
    SetupResult::ok()
}

/// Deletes the `FastFilesUsers` local group (not-found treated as success).
pub fn delete_authorized_client_group() -> SetupResult {
    let group_name = to_wide_null(AUTHORIZED_CLIENT_GROUP_NAME);
    // SAFETY: `group_name` is a valid NUL-terminated UTF-16 string.
    let status = unsafe { NetLocalGroupDel(std::ptr::null(), group_name.as_ptr()) };
    if status != NERR_Success && status != NERR_GroupNotFound {
        return SetupResult::failure(status);
    }
    SetupResult::ok()
}

/// Safe wrapper over `is_user_in_authorized_client_group` for an `OwnedSid`.
pub fn is_sid_in_authorized_client_group(user_sid: &OwnedSid) -> bool {
    if !user_sid.is_valid() {
        return false;
    }
    // SAFETY: `user_sid` owns a valid Win32 SID buffer for the duration of this call.
    unsafe { is_user_in_authorized_client_group(user_sid.as_psid()) }
}

/// Whether this process may use what is granted to `FastFilesUsers`. Unlike the live membership
/// below this is fixed when the user signs in, so it stays false for a user who was just added.
pub fn is_current_token_in_authorized_client_group() -> bool {
    let Some(group_sid) = lookup_account_sid(AUTHORIZED_CLIENT_GROUP_NAME) else {
        return false;
    };
    let mut is_member = 0;
    // SAFETY: `group_sid` is a valid SID; a null token means the calling thread's own.
    let ok =
        unsafe { CheckTokenMembership(std::ptr::null_mut(), group_sid.as_psid(), &mut is_member) };
    ok != 0 && is_member != 0
}

/// Queries live membership of `FastFilesUsers` via `NetLocalGroupGetMembers`
/// (deliberately not checking a cached logon token).
///
/// # Safety
/// If non-null, `user_sid` must point to a valid, initialized Win32 `SID` structure
/// for the duration of this call.
pub unsafe fn is_user_in_authorized_client_group(user_sid: PSID) -> bool {
    if user_sid.is_null() {
        return false;
    }
    let group_name = to_wide_null(AUTHORIZED_CLIENT_GROUP_NAME);
    let mut buffer: *mut u8 = std::ptr::null_mut();
    let mut entries_read = 0u32;
    let mut total_entries = 0u32;

    // SAFETY: All pointers are valid; `buffer` will be freed by `_guard` if non-null.
    let status = unsafe {
        NetLocalGroupGetMembers(
            std::ptr::null(),
            group_name.as_ptr(),
            1,
            &mut buffer,
            MAX_PREFERRED_LENGTH,
            &mut entries_read,
            &mut total_entries,
            std::ptr::null_mut(),
        )
    };
    let _guard = NetApiBufferGuard(buffer);
    if status != NERR_Success || buffer.is_null() {
        return false;
    }

    // SAFETY: `NetLocalGroupGetMembers` at level 1 returned `entries_read` contiguous
    // `LOCALGROUP_MEMBERS_INFO_1` structs inside `buffer`.
    let members = unsafe {
        std::slice::from_raw_parts(
            buffer as *const LOCALGROUP_MEMBERS_INFO_1,
            entries_read as usize,
        )
    };
    for member in members {
        if !member.lgrmi1_sid.is_null() {
            // SAFETY: Both `user_sid` and `member.lgrmi1_sid` are non-null SIDs.
            if unsafe { EqualSid(user_sid, member.lgrmi1_sid) } != 0 {
                return true;
            }
        }
    }
    false
}
