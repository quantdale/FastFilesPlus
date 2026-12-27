//! Pipe client handshake authentication and periodic revalidation.
//!
//! Aborts the process immediately if `RevertToSelf` fails so a service thread
//! never continues executing under an impersonated client token.

use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::path::{Path, PathBuf};

use ff_protocol::commands::HandshakeRejectReason;
use ff_setup::authenticode::verify_pinned_signature;
use ff_setup::group_setup::is_user_in_authorized_client_group;
use ff_setup::identifiers::ENGINE_EXE_NAME;
use ff_setup::peer_image_match::is_expected_installed_binary;
use ff_setup::pinned_signatures::ENGINE_THUMBPRINT;
use windows_sys::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::Security::{
    CopySid, GetLengthSid, GetTokenInformation, PSID, RevertToSelf, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, ImpersonateNamedPipeClient};
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenThreadToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, WaitForSingleObject,
};

use crate::win32_util::Win32Handle;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> HANDLE;
}

struct ImpersonationGuard {
    active: bool,
}

impl Drop for ImpersonationGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: Paired with a successful `ImpersonateNamedPipeClient` on this thread.
            if unsafe { RevertToSelf() } == 0 {
                std::process::abort();
            }
        }
    }
}

/// Retained per-connection peer identity for wait-free liveness checks and
/// periodic live `FastFilesUsers` revalidation.
pub struct ClientIdentity {
    process_handle: Win32Handle,
    user_sid_buffer: Vec<u8>,
}

impl ClientIdentity {
    #[must_use]
    pub fn user_sid(&self) -> PSID {
        if self.user_sid_buffer.is_empty() {
            std::ptr::null_mut()
        } else {
            self.user_sid_buffer.as_ptr() as PSID
        }
    }
}

fn get_process_image_path(process_handle: HANDLE) -> Option<PathBuf> {
    let mut buf = vec![0u16; 4096];
    let mut size = buf.len() as u32;
    // SAFETY: `process_handle` is open with `PROCESS_QUERY_LIMITED_INFORMATION`.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            process_handle,
            PROCESS_NAME_WIN32,
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    if ok == 0 || size == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..size as usize])))
}

fn open_impersonated_client_process(pipe_handle: HANDLE, client_pid: u32) -> Option<Win32Handle> {
    // SAFETY: `pipe_handle` is a valid connected named-pipe handle.
    if unsafe { ImpersonateNamedPipeClient(pipe_handle) } == 0 {
        return None;
    }
    let _impersonation = ImpersonationGuard { active: true };
    // SAFETY: `OpenProcess` runs under the impersonated client's own token.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            0,
            client_pid,
        )
    };
    drop(_impersonation);
    Win32Handle::from_raw(raw)
}

fn get_impersonated_client_user_sid(pipe_handle: HANDLE) -> Option<Vec<u8>> {
    // SAFETY: `pipe_handle` is a valid connected named-pipe handle.
    if unsafe { ImpersonateNamedPipeClient(pipe_handle) } == 0 {
        return None;
    }
    let _impersonation = ImpersonationGuard { active: true };

    let mut raw_token: HANDLE = std::ptr::null_mut();
    // SAFETY: `GetCurrentThread()` returns a pseudo-handle; `OpenAsSelf = TRUE (1)` queries under service rights.
    let ok = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut raw_token) };
    if ok == 0 {
        return None;
    }
    let token = Win32Handle::from_raw(raw_token)?;

    let mut needed = 0u32;
    // SAFETY: Probing `TokenUser` buffer size.
    unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed < size_of::<TOKEN_USER>() as u32 {
        return None;
    }

    let word_count = (needed as usize).div_ceil(size_of::<u64>());
    let mut words = vec![0u64; word_count];
    // SAFETY: `words` is 8-byte aligned and sized at least `needed` bytes.
    let ok_info = unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenUser,
            words.as_mut_ptr() as *mut core::ffi::c_void,
            needed,
            &mut needed,
        )
    };
    if ok_info == 0 {
        return None;
    }

    // SAFETY: `GetTokenInformation` wrote a valid `TOKEN_USER` struct into `words`.
    let sid = unsafe { (*(words.as_ptr() as *const TOKEN_USER)).User.Sid };
    if sid.is_null() {
        return None;
    }
    // SAFETY: `sid` is a valid SID pointer inside `words`.
    let sid_len = unsafe { GetLengthSid(sid) };
    if sid_len == 0 {
        return None;
    }
    let mut sid_copy = vec![0u8; sid_len as usize];
    // SAFETY: `sid_copy` has `sid_len` writable bytes and `sid` is a valid SID.
    if unsafe { CopySid(sid_len, sid_copy.as_mut_ptr() as PSID, sid) } == 0 {
        return None;
    }
    Some(sid_copy)
}

/// Verifies the connecting pipe client at `Handshake`:
/// 1. `GetNamedPipeClientProcessId`
/// 2. `ImpersonateNamedPipeClient` -> `OpenProcess` -> `RevertToSelf` (aborts on failure)
/// 3. `QueryFullProcessImageNameW` matches `<install_dir>\FastFilesEngine.exe`
/// 4. Handle-bound Authenticode signature matches pinned `ENGINE_THUMBPRINT`
/// 5. `ImpersonateNamedPipeClient` -> `OpenThreadToken` -> live `FastFilesUsers` check
pub fn verify_client_at_handshake(
    pipe: BorrowedHandle<'_>,
    install_dir: &Path,
) -> Result<ClientIdentity, HandshakeRejectReason> {
    let pipe_handle = pipe.as_raw_handle();
    let mut client_pid = 0u32;
    // SAFETY: `pipe_handle` is a valid connected named-pipe handle.
    if unsafe { GetNamedPipeClientProcessId(pipe_handle, &mut client_pid) } == 0 {
        return Err(HandshakeRejectReason::UnverifiedImagePath);
    }

    let Some(process_handle) = open_impersonated_client_process(pipe_handle, client_pid) else {
        return Err(HandshakeRejectReason::UnverifiedImagePath);
    };

    let Some(image_path) = get_process_image_path(process_handle.as_raw()) else {
        return Err(HandshakeRejectReason::UnverifiedImagePath);
    };

    if !is_expected_installed_binary(&image_path, install_dir, ENGINE_EXE_NAME) {
        return Err(HandshakeRejectReason::UnverifiedImagePath);
    }

    if !verify_pinned_signature(&image_path, &ENGINE_THUMBPRINT) {
        return Err(HandshakeRejectReason::UnverifiedSignature);
    }

    let Some(user_sid_buffer) = get_impersonated_client_user_sid(pipe_handle) else {
        return Err(HandshakeRejectReason::NotAuthorizedGroup);
    };

    let sid_ptr = user_sid_buffer.as_ptr() as PSID;
    // SAFETY: `sid_ptr` points to a complete copied SID in `user_sid_buffer`.
    if !unsafe { is_user_in_authorized_client_group(sid_ptr) } {
        return Err(HandshakeRejectReason::NotAuthorizedGroup);
    }

    Ok(ClientIdentity {
        process_handle,
        user_sid_buffer,
    })
}

/// Revalidates an established client using its retained process handle and user SID.
#[must_use]
pub fn revalidate_client(identity: &ClientIdentity, install_dir: &Path) -> bool {
    // SAFETY: `identity.process_handle` is open with `SYNCHRONIZE`.
    if unsafe { WaitForSingleObject(identity.process_handle.as_raw(), 0) } != WAIT_TIMEOUT {
        return false;
    }

    let Some(image_path) = get_process_image_path(identity.process_handle.as_raw()) else {
        return false;
    };

    if !is_expected_installed_binary(&image_path, install_dir, ENGINE_EXE_NAME) {
        return false;
    }

    if !verify_pinned_signature(&image_path, &ENGINE_THUMBPRINT) {
        return false;
    }

    let sid_ptr = identity.user_sid();
    // SAFETY: `sid_ptr` points to a complete copied SID in `identity.user_sid_buffer`.
    unsafe { is_user_in_authorized_client_group(sid_ptr) }
}
