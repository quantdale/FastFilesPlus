//! Explicit-ACE (`SetEntriesInAclW` / `EXPLICIT_ACCESS_W`) security descriptors
//! for pipes, SCM service objects, install directories, and hardened log/dump directories.

use std::mem::size_of;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, GENERIC_EXECUTE, GENERIC_READ, TRUE,
};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, SetEntriesInAclW, TRUSTEE_IS_GROUP, TRUSTEE_IS_SID, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACE_FLAGS, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CONTAINER_INHERIT_ACE,
    CreateWellKnownSid, GetAclInformation, GetSecurityDescriptorDacl, GetTokenInformation,
    InitializeSecurityDescriptor, IsValidSecurityDescriptor, LookupAccountNameW,
    MakeSelfRelativeSD, NO_INHERITANCE, OBJECT_INHERIT_ACE, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SID_NAME_USE,
    SetSecurityDescriptorDacl, SidTypeUser, TOKEN_QUERY, TOKEN_USER, TokenUser,
    WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinBuiltinUsersSid, WinLocalSystemSid,
};

const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ALL_ACCESS, FILE_CREATE_PIPE_INSTANCE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};
use windows_sys::Win32::System::Services::{
    SERVICE_ALL_ACCESS, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::identifiers::SERVICE_VIRTUAL_ACCOUNT_NAME;
use crate::win32_util::{LocalFreeGuard, Win32Handle, to_wide_null};

/// Owns the raw SID bytes returned by `LookupAccountNameW` or `CreateWellKnownSid`.
#[derive(Debug, Clone)]
pub struct OwnedSid {
    buffer: Vec<u8>,
}

impl OwnedSid {
    /// Wraps a raw SID byte buffer.
    pub fn from_bytes(buffer: Vec<u8>) -> Self {
        Self { buffer }
    }

    /// Returns the raw `PSID` pointing into this buffer (valid for `&self`).
    pub fn as_psid(&self) -> PSID {
        if self.buffer.is_empty() {
            std::ptr::null_mut()
        } else {
            self.buffer.as_ptr() as PSID
        }
    }

    /// Returns `true` when the buffer is non-empty.
    pub fn is_valid(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// Returns the raw SID bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buffer
    }
}

/// Self-contained, heap-owned absolute security descriptor whose DACL lives in
/// `acl_buffer`. Both buffers are heap-pinned 8-byte-aligned (`Box<[u64]>`) so
/// moving `OwnedSecurityDescriptor` never invalidates the internal DACL pointer.
#[derive(Debug)]
pub struct OwnedSecurityDescriptor {
    descriptor_buffer: Box<[u64]>,
    // Retained for the lifetime of `descriptor_buffer` because the absolute
    // SECURITY_DESCRIPTOR's DACL pointer references this heap buffer directly.
    #[allow(dead_code)]
    acl_buffer: Box<[u64]>,
}

impl OwnedSecurityDescriptor {
    /// Returns a `SECURITY_ATTRIBUTES` (`bInheritHandle = FALSE`) borrowing `self`.
    pub fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor_buffer.as_ptr() as PSECURITY_DESCRIPTOR,
            bInheritHandle: 0,
        }
    }

    /// Returns the raw `PSECURITY_DESCRIPTOR` pointer borrowing `self`.
    pub fn as_security_descriptor_ptr(&self) -> PSECURITY_DESCRIPTOR {
        self.descriptor_buffer.as_ptr() as PSECURITY_DESCRIPTOR
    }

    /// Extracts the `DACL` pointer via `GetSecurityDescriptorDacl`.
    pub fn dacl_ptr(&self) -> Option<*mut ACL> {
        let mut dacl_present = 0;
        let mut dacl_defaulted = 0;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `self.descriptor_buffer` holds an initialized absolute SECURITY_DESCRIPTOR
        // whose DACL points into `self.acl_buffer`.
        let ok = unsafe {
            GetSecurityDescriptorDacl(
                self.as_security_descriptor_ptr(),
                &mut dacl_present,
                &mut dacl,
                &mut dacl_defaulted,
            )
        };
        if ok != 0 && dacl_present != 0 && !dacl.is_null() {
            Some(dacl)
        } else {
            None
        }
    }

    /// Converts this absolute security descriptor into a relocatable,
    /// self-relative `SECURITY_DESCRIPTOR` byte buffer (`MakeSelfRelativeSD`).
    pub fn to_self_relative_sd(&self) -> Option<Vec<u8>> {
        let abs_sd = self.as_security_descriptor_ptr();
        let mut needed: u32 = 0;
        // SAFETY: Querying required buffer length with null destination and `needed = 0`.
        let ok = unsafe { MakeSelfRelativeSD(abs_sd, std::ptr::null_mut(), &mut needed) };
        if ok == 0 {
            // SAFETY: Thread-local `GetLastError` read.
            let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            if err != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
        }
        if needed == 0 {
            return None;
        }
        let mut out = vec![0u8; needed as usize];
        // SAFETY: `abs_sd` is valid and `out` has length `needed`.
        let ok = unsafe {
            MakeSelfRelativeSD(
                abs_sd,
                out.as_mut_ptr() as PSECURITY_DESCRIPTOR,
                &mut needed,
            )
        };
        if ok == 0 {
            return None;
        }
        out.truncate(needed as usize);
        // SAFETY: `out` was populated by `MakeSelfRelativeSD`.
        if unsafe { IsValidSecurityDescriptor(out.as_ptr() as PSECURITY_DESCRIPTOR) } == 0 {
            return None;
        }
        Some(out)
    }
}

fn make_grant(sid: PSID, access_rights: u32, inheritance: ACE_FLAGS) -> EXPLICIT_ACCESS_W {
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: access_rights,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_GROUP,
            ptstrName: sid as *mut u16,
        },
    }
}

fn build_from_explicit_access(
    entries: &mut [EXPLICIT_ACCESS_W],
) -> Option<OwnedSecurityDescriptor> {
    let mut raw_acl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `entries` is a valid slice of initialized `EXPLICIT_ACCESS_W` structs whose
    // `ptstrName` SIDs outlive this call.
    let status = unsafe {
        SetEntriesInAclW(
            entries.len() as u32,
            entries.as_ptr(),
            std::ptr::null(),
            &mut raw_acl,
        )
    };
    if status != ERROR_SUCCESS || raw_acl.is_null() {
        return None;
    }
    let _acl_guard = LocalFreeGuard::new(raw_acl as *mut core::ffi::c_void)?;

    let mut size_info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `raw_acl` is a valid ACL returned by `SetEntriesInAclW`.
    let got_info = unsafe {
        GetAclInformation(
            raw_acl,
            (&raw mut size_info) as *mut core::ffi::c_void,
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    if got_info == 0 {
        return None;
    }
    let acl_size =
        (size_info.AclBytesInUse as usize).checked_add(size_info.AclBytesFree as usize)?;
    if acl_size == 0 {
        return None;
    }

    let acl_words = acl_size.div_ceil(size_of::<u64>());
    let mut acl_vec = vec![0u64; acl_words];
    // SAFETY: `raw_acl` points to `acl_size` valid bytes and `acl_vec` has
    // `acl_words * 8 >= acl_size` writable bytes that do not overlap `raw_acl`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            raw_acl as *const u8,
            acl_vec.as_mut_ptr() as *mut u8,
            acl_size,
        );
    }
    let acl_buffer: Box<[u64]> = acl_vec.into_boxed_slice();

    let sd_words = size_of::<SECURITY_DESCRIPTOR>().div_ceil(size_of::<u64>());
    let mut descriptor_buffer: Box<[u64]> = vec![0u64; sd_words].into_boxed_slice();
    let sd_ptr = descriptor_buffer.as_mut_ptr() as PSECURITY_DESCRIPTOR;

    // SAFETY: `sd_ptr` points to `SECURITY_DESCRIPTOR_MIN_LENGTH` bytes.
    if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0 {
        return None;
    }
    // SAFETY: `sd_ptr` is initialized and `acl_buffer` is a valid ACL that stays pinned
    // inside `OwnedSecurityDescriptor`.
    if unsafe { SetSecurityDescriptorDacl(sd_ptr, TRUE, acl_buffer.as_ptr() as *const ACL, 0) } == 0
    {
        return None;
    }
    // SAFETY: `sd_ptr` has been initialized and assigned a valid DACL.
    if unsafe { IsValidSecurityDescriptor(sd_ptr) } == 0 {
        return None;
    }

    Some(OwnedSecurityDescriptor {
        descriptor_buffer,
        acl_buffer,
    })
}

fn get_well_known_sid(sid_type: WELL_KNOWN_SID_TYPE) -> Option<OwnedSid> {
    let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = buf.len() as u32;
    // SAFETY: `buf` has capacity `SECURITY_MAX_SID_SIZE`.
    let ok = unsafe {
        CreateWellKnownSid(
            sid_type,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as PSID,
            &mut size,
        )
    };
    if ok == 0 {
        return None;
    }
    buf.truncate(size as usize);
    Some(OwnedSid::from_bytes(buf))
}

/// Resolves an account or local group name to its SID.
pub fn lookup_account_sid(account_name: &str) -> Option<OwnedSid> {
    lookup_account(account_name).map(|(sid, _)| sid)
}

/// Whether `account_name` names one person's account, not a group or a well-known identity.
pub fn is_user_account(account_name: &str) -> bool {
    lookup_account(account_name).is_some_and(|(_, sid_use)| sid_use == SidTypeUser)
}

fn lookup_account(account_name: &str) -> Option<(OwnedSid, SID_NAME_USE)> {
    if account_name.is_empty() {
        return None;
    }
    let wide_name = to_wide_null(account_name);
    let mut sid_buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sid_size = sid_buf.len() as u32;
    let mut domain_buf = [0u16; 256];
    let mut domain_size = domain_buf.len() as u32;
    let mut sid_use = 0;

    // SAFETY: All output buffers and lengths are valid for `LookupAccountNameW`.
    let ok = unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            wide_name.as_ptr(),
            sid_buf.as_mut_ptr() as PSID,
            &mut sid_size,
            domain_buf.as_mut_ptr(),
            &mut domain_size,
            &mut sid_use,
        )
    };
    if ok == 0 {
        return None;
    }
    sid_buf.truncate(sid_size as usize);
    Some((OwnedSid::from_bytes(sid_buf), sid_use))
}

/// Returns the well-known `NT AUTHORITY\SYSTEM` (`S-1-5-18`) SID.
pub fn get_local_system_sid() -> Option<OwnedSid> {
    get_well_known_sid(WinLocalSystemSid)
}

/// Returns the well-known `BUILTIN\Administrators` (`S-1-5-32-544`) SID.
pub fn get_builtin_administrators_sid() -> Option<OwnedSid> {
    get_well_known_sid(WinBuiltinAdministratorsSid)
}

/// Security descriptor for the privileged `FastFiles.Svc.Ctrl` named pipe:
/// - `LocalSystem`: `FILE_ALL_ACCESS`
/// - `BUILTIN\Administrators`: `FILE_ALL_ACCESS`
/// - `FastFilesUsers`: `(FILE_GENERIC_READ | FILE_GENERIC_WRITE) & !FILE_CREATE_PIPE_INSTANCE`
pub fn build_pipe_security_descriptor(client_group_sid: PSID) -> Option<OwnedSecurityDescriptor> {
    if client_group_sid.is_null() {
        return None;
    }
    let system_sid = get_local_system_sid()?;
    let admin_sid = get_builtin_administrators_sid()?;
    let mut entries = [
        make_grant(system_sid.as_psid(), FILE_ALL_ACCESS, NO_INHERITANCE),
        make_grant(admin_sid.as_psid(), FILE_ALL_ACCESS, NO_INHERITANCE),
        make_grant(
            client_group_sid,
            (FILE_GENERIC_READ | FILE_GENERIC_WRITE) & !FILE_CREATE_PIPE_INSTANCE,
            NO_INHERITANCE,
        ),
    ];
    build_from_explicit_access(&mut entries)
}

/// Security descriptor for `FastFilesEngine`'s same-privilege UI control pipe:
/// - `LocalSystem`: `FILE_ALL_ACCESS`
/// - Current process `TokenUser` SID: `FILE_GENERIC_READ | FILE_GENERIC_WRITE`
///   (retains `FILE_CREATE_PIPE_INSTANCE` so `UiServer` can create replacement instances).
pub fn build_current_user_pipe_security_descriptor() -> Option<OwnedSecurityDescriptor> {
    let system_sid = get_local_system_sid()?;

    let mut raw_token = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle; `raw_token` receives the token handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
        return None;
    }
    let token_guard = Win32Handle::from_raw(raw_token)?;

    let mut needed: u32 = 0;
    // SAFETY: Probing required `TokenUser` buffer size.
    unsafe {
        GetTokenInformation(
            token_guard.as_raw(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed < size_of::<TOKEN_USER>() as u32 {
        return None;
    }
    let mut token_buf = vec![0u8; needed as usize];
    // SAFETY: `token_buf` has size `needed` bytes and `token_guard` is open with `TOKEN_QUERY`.
    let ok = unsafe {
        GetTokenInformation(
            token_guard.as_raw(),
            TokenUser,
            token_buf.as_mut_ptr() as *mut core::ffi::c_void,
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: `token_buf` was populated with a valid `TOKEN_USER` structure of size `needed`.
    let user_sid = unsafe { (*(token_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
    if user_sid.is_null() {
        return None;
    }

    let mut entries = [
        make_grant(system_sid.as_psid(), FILE_ALL_ACCESS, NO_INHERITANCE),
        make_grant(
            user_sid,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            NO_INHERITANCE,
        ),
    ];
    build_from_explicit_access(&mut entries)
}

/// SCM object security descriptor for `FastFilesIndexSvc`:
/// - `LocalSystem` & `Administrators`: `SERVICE_ALL_ACCESS`
/// - `FastFilesUsers`: `SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG` ONLY.
pub fn build_service_object_security_descriptor(
    client_group_sid: PSID,
) -> Option<OwnedSecurityDescriptor> {
    if client_group_sid.is_null() {
        return None;
    }
    let system_sid = get_local_system_sid()?;
    let admin_sid = get_builtin_administrators_sid()?;
    let mut entries = [
        make_grant(system_sid.as_psid(), SERVICE_ALL_ACCESS, NO_INHERITANCE),
        make_grant(admin_sid.as_psid(), SERVICE_ALL_ACCESS, NO_INHERITANCE),
        make_grant(
            client_group_sid,
            SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
            NO_INHERITANCE,
        ),
    ];
    build_from_explicit_access(&mut entries)
}

/// Install-directory security descriptor constructed from pre-resolved SIDs:
/// - `LocalSystem` & `Administrators`: `FILE_ALL_ACCESS`
/// - `service_sid`, `client_group_sid` & `BUILTIN\Users`: `GENERIC_READ | GENERIC_EXECUTE`
///
/// `BUILTIN\Users` gets what `%ProgramFiles%` grants by default, which this protected DACL would
/// otherwise take away. Without it only administrators and members of `FastFilesUsers` could start
/// FastFiles, and a new member counts only after signing in again. The folder holds only the
/// published programs and manifest; the right to reach the service still comes from the pipe DACL.
pub fn build_install_dir_security_descriptor_for_sids(
    client_group_sid: PSID,
    service_sid: PSID,
) -> Option<OwnedSecurityDescriptor> {
    if client_group_sid.is_null() || service_sid.is_null() {
        return None;
    }
    let system_sid = get_local_system_sid()?;
    let admin_sid = get_builtin_administrators_sid()?;
    let users_sid = get_well_known_sid(WinBuiltinUsersSid)?;
    let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let read = GENERIC_READ | GENERIC_EXECUTE;
    let mut entries = [
        make_grant(system_sid.as_psid(), FILE_ALL_ACCESS, inherit),
        make_grant(admin_sid.as_psid(), FILE_ALL_ACCESS, inherit),
        make_grant(service_sid, read, inherit),
        make_grant(client_group_sid, read, inherit),
        make_grant(users_sid.as_psid(), read, inherit),
    ];
    build_from_explicit_access(&mut entries)
}

/// Install-directory security descriptor resolving `NT SERVICE\FastFilesIndexSvc`.
pub fn build_install_dir_security_descriptor(
    client_group_sid: PSID,
) -> Option<OwnedSecurityDescriptor> {
    let service_sid = lookup_account_sid(SERVICE_VIRTUAL_ACCOUNT_NAME)?;
    build_install_dir_security_descriptor_for_sids(client_group_sid, service_sid.as_psid())
}

/// Admin-only security descriptor from a pre-resolved service SID
/// (`LocalSystem`, `Administrators`, `service_sid` -> `FILE_ALL_ACCESS`).
pub fn build_admin_only_security_descriptor_for_sid(
    service_sid: PSID,
) -> Option<OwnedSecurityDescriptor> {
    if service_sid.is_null() {
        return None;
    }
    let system_sid = get_local_system_sid()?;
    let admin_sid = get_builtin_administrators_sid()?;
    let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let mut entries = [
        make_grant(system_sid.as_psid(), FILE_ALL_ACCESS, inherit),
        make_grant(admin_sid.as_psid(), FILE_ALL_ACCESS, inherit),
        make_grant(service_sid, FILE_ALL_ACCESS, inherit),
    ];
    build_from_explicit_access(&mut entries)
}

/// Admin-only security descriptor resolving `NT SERVICE\FastFilesIndexSvc`.
pub fn build_admin_only_security_descriptor() -> Option<OwnedSecurityDescriptor> {
    let service_sid = lookup_account_sid(SERVICE_VIRTUAL_ACCOUNT_NAME)?;
    build_admin_only_security_descriptor_for_sid(service_sid.as_psid())
}

/// Admin-only descriptor that includes `NT SERVICE\FastFilesIndexSvc` when
/// resolvable and falls back to `LocalSystem` + `BUILTIN\Administrators`.
pub fn build_admin_or_system_security_descriptor() -> Option<OwnedSecurityDescriptor> {
    if let Some(full) = build_admin_only_security_descriptor() {
        return Some(full);
    }
    let system_sid = get_local_system_sid()?;
    let admin_sid = get_builtin_administrators_sid()?;
    let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let mut entries = [
        make_grant(system_sid.as_psid(), FILE_ALL_ACCESS, inherit),
        make_grant(admin_sid.as_psid(), FILE_ALL_ACCESS, inherit),
    ];
    build_from_explicit_access(&mut entries)
}
