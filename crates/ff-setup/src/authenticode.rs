//! Handle-bound Authenticode signature verification (`WinVerifyTrust` with
//! `WTD_REVOKE_NONE` and `WTD_SAFER_FLAG`) and leaf SHA-1 thumbprint pinning.

use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_SUCCESS, GENERIC_READ, HANDLE, HWND, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Cryptography::{
    CERT_SHA1_HASH_PROP_ID, CertGetCertificateContextProperty,
};
use windows_sys::Win32::Security::WinTrust::{
    CRYPT_PROVIDER_SGNR, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_SAFER_FLAG, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvCertFromChain, WinVerifyTrust,
};

enum CryptProviderData {}

#[link(name = "wintrust")]
unsafe extern "system" {
    fn WTHelperProvDataFromStateData(h_state_data: HANDLE) -> *mut CryptProviderData;
    fn WTHelperGetProvSignerFromChain(
        p_prov_data: *mut CryptProviderData,
        idx_signer: u32,
        f_counter_signer: i32,
        idx_counter_signer: u32,
    ) -> *mut CRYPT_PROVIDER_SGNR;
}
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, GetFileInformationByHandle, OPEN_EXISTING,
};

use crate::pinned_signatures::Thumbprint;
#[cfg(not(feature = "diagnostic-allow-unsigned"))]
use crate::pinned_signatures::{constant_time_thumbprint_equal, is_placeholder_thumbprint};
use crate::win32_util::{Win32Handle, get_final_path, path_to_wide_null, to_wide_null};

/// RAII guard ensuring `WTD_STATEACTION_CLOSE` is always invoked after
/// `WTD_STATEACTION_VERIFY`.
struct WinTrustStateGuard {
    action: windows_sys::core::GUID,
    trust_data: WINTRUST_DATA,
}

impl Drop for WinTrustStateGuard {
    fn drop(&mut self) {
        self.trust_data.dwStateAction = WTD_STATEACTION_CLOSE;
        // SAFETY: `self.trust_data` was initialized for `WinVerifyTrust(..., WTD_STATEACTION_VERIFY)`
        // and must be closed once via `WTD_STATEACTION_CLOSE`.
        unsafe {
            WinVerifyTrust(
                INVALID_HANDLE_VALUE as HWND,
                &mut self.action,
                (&raw mut self.trust_data) as *mut core::ffi::c_void,
            );
        }
    }
}

unsafe fn extract_signer_thumbprint(provider_data: *mut CryptProviderData) -> Option<Thumbprint> {
    if provider_data.is_null() {
        return None;
    }
    // SAFETY: `provider_data` is valid while WinTrust state is open before `WTD_STATEACTION_CLOSE`.
    let signer = unsafe { WTHelperGetProvSignerFromChain(provider_data, 0, 0, 0) };
    // SAFETY: `signer` is non-null iff `WTHelperGetProvSignerFromChain` succeeded.
    if signer.is_null() || unsafe { (*signer).csCertChain } == 0 {
        return None;
    }
    // SAFETY: `signer` has at least one certificate in its chain.
    let cert = unsafe { WTHelperGetProvCertFromChain(signer, 0) };
    // SAFETY: `cert` is non-null iff `WTHelperGetProvCertFromChain` succeeded.
    if cert.is_null() || unsafe { (*cert).pCert }.is_null() {
        return None;
    }
    let mut thumbprint: Thumbprint = [0u8; 20];
    let mut size = thumbprint.len() as u32;
    // SAFETY: `(*cert).pCert` is a valid `PCCERT_CONTEXT` and `thumbprint` has 20 bytes.
    let ok = unsafe {
        CertGetCertificateContextProperty(
            (*cert).pCert,
            CERT_SHA1_HASH_PROP_ID,
            thumbprint.as_mut_ptr() as *mut core::ffi::c_void,
            &mut size,
        )
    };
    if ok != 0 && size == thumbprint.len() as u32 {
        Some(thumbprint)
    } else {
        None
    }
}

/// Verifies the exact file object represented by `file_handle` with `WinVerifyTrust`
/// (`WTD_UI_NONE`, `WTD_REVOKE_NONE`, `WTD_CHOICE_FILE`, `WTD_SAFER_FLAG`) and returns
/// the leaf signing certificate's SHA-1 thumbprint.
pub fn verify_authenticode_and_get_thumbprint(
    file_handle: HANDLE,
    canonical_path: &str,
) -> Option<Thumbprint> {
    if file_handle.is_null() || file_handle == INVALID_HANDLE_VALUE || canonical_path.is_empty() {
        return None;
    }

    let wide_path = to_wide_null(canonical_path);
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: wide_path.as_ptr(),
        hFile: file_handle,
        pgKnownSubject: std::ptr::null_mut(),
    };

    let trust_data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        pPolicyCallbackData: std::ptr::null_mut(),
        pSIPClientData: std::ptr::null_mut(),
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        hWVTStateData: std::ptr::null_mut(),
        pwszURLReference: std::ptr::null_mut(),
        dwProvFlags: WTD_SAFER_FLAG,
        dwUIContext: 0,
        pSignatureSettings: std::ptr::null_mut(),
    };

    let mut guard = WinTrustStateGuard {
        action: WINTRUST_ACTION_GENERIC_VERIFY_V2,
        trust_data,
    };

    // SAFETY: `wide_path` and `file_info` outlive `guard`; `guard`'s `Drop` closes `hWVTStateData`.
    let status = unsafe {
        WinVerifyTrust(
            INVALID_HANDLE_VALUE as HWND,
            &mut guard.action,
            (&raw mut guard.trust_data) as *mut core::ffi::c_void,
        )
    };
    if status != ERROR_SUCCESS as i32 {
        return None;
    }

    // SAFETY: `hWVTStateData` is live until `guard` drops.
    let provider_data = unsafe { WTHelperProvDataFromStateData(guard.trust_data.hWVTStateData) };
    // SAFETY: `provider_data` is live until `guard` drops.
    unsafe { extract_signer_thumbprint(provider_data) }
}

/// Opens a regular non-reparse file with `FILE_SHARE_READ` only and delegates
/// to the handle-bound verifier.
pub fn verify_authenticode_and_get_thumbprint_at_path(file_path: &Path) -> Option<Thumbprint> {
    if file_path.as_os_str().is_empty() {
        return None;
    }
    let wide_path = path_to_wide_null(file_path);
    // SAFETY: Opening file with `FILE_SHARE_READ` only and `FILE_FLAG_OPEN_REPARSE_POINT`.
    let raw_handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            GENERIC_READ | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let handle = Win32Handle::from_raw(raw_handle)?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is valid.
    let got_info = unsafe { GetFileInformationByHandle(handle.as_raw(), &mut info) != 0 };
    if !got_info
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return None;
    }

    let canonical_path = get_final_path(handle.as_raw())?;
    verify_authenticode_and_get_thumbprint(handle.as_raw(), &canonical_path)
}

/// Verifies `file_path`'s Authenticode signature and matches its leaf SHA-1
/// thumbprint against `expected` in constant time. Fails closed on placeholder pins.
pub fn verify_pinned_signature(file_path: &Path, expected: &Thumbprint) -> bool {
    #[cfg(feature = "diagnostic-allow-unsigned")]
    {
        let _ = (file_path, expected);
        true
    }
    #[cfg(not(feature = "diagnostic-allow-unsigned"))]
    {
        if is_placeholder_thumbprint(expected) {
            return false;
        }
        verify_authenticode_and_get_thumbprint_at_path(file_path)
            .is_some_and(|actual| constant_time_thumbprint_equal(&actual, expected))
    }
}

/// Handle-bound counterpart to `verify_pinned_signature`.
pub fn verify_pinned_signature_handle(
    file_handle: HANDLE,
    canonical_path: &str,
    expected: &Thumbprint,
) -> bool {
    #[cfg(feature = "diagnostic-allow-unsigned")]
    {
        let _ = (file_handle, canonical_path, expected);
        true
    }
    #[cfg(not(feature = "diagnostic-allow-unsigned"))]
    {
        if is_placeholder_thumbprint(expected) {
            return false;
        }
        verify_authenticode_and_get_thumbprint(file_handle, canonical_path)
            .is_some_and(|actual| constant_time_thumbprint_equal(&actual, expected))
    }
}
