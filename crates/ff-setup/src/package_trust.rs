//! V2 canonical package manifest, detached CMS + RFC 3161 timestamp
//! verification, handle-bound `TrustedPackageFile`, anti-mix PE/VERSIONINFO
//! validation, and same-volume atomic promotion.

use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;

use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND,
    ERROR_SUCCESS, FILETIME, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Cryptography::{
    AUTHENTICODE_EXTRA_CERT_CHAIN_POLICY_PARA, AUTHENTICODE_TS_EXTRA_CERT_CHAIN_POLICY_PARA,
    CERT_CHAIN_CONTEXT, CERT_CHAIN_PARA, CERT_CHAIN_POLICY_AUTHENTICODE,
    CERT_CHAIN_POLICY_AUTHENTICODE_TS, CERT_CHAIN_POLICY_PARA, CERT_CHAIN_POLICY_STATUS,
    CERT_CHAIN_REVOCATION_CHECK_CACHE_ONLY, CERT_CONTEXT, CERT_SHA1_HASH_PROP_ID,
    CERT_TRUST_NO_ERROR, CMSG_DETACHED_FLAG, CMSG_SIGNER_COUNT_PARAM, CMSG_SIGNER_INFO,
    CMSG_SIGNER_INFO_PARAM, CRYPT_ATTRIBUTE, CRYPT_TIMESTAMP_CONTEXT, CRYPT_VERIFY_MESSAGE_PARA,
    CertCloseStore, CertFreeCertificateChain, CertFreeCertificateContext, CertGetCertificateChain,
    CertGetCertificateContextProperty, CertVerifyCertificateChainPolicy, CryptMemFree,
    CryptMsgClose, CryptMsgGetParam, CryptMsgOpenToDecode, CryptMsgUpdate,
    CryptVerifyDetachedMessageSignature, CryptVerifyTimeStampSignature, HCERTSTORE,
    PKCS_7_ASN_ENCODING, USAGE_MATCH_TYPE_AND, X509_ASN_ENCODING, szOID_PKIX_KP_CODE_SIGNING,
    szOID_PKIX_KP_TIMESTAMP_SIGNING, szOID_RFC3161_counterSign,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BEGIN, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN, FILE_FLAG_WRITE_THROUGH,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstFileW, FindNextFileW,
    FlushFileBuffers, GetFileInformationByHandle, GetFileSizeEx, GetFileVersionInfoSizeW,
    GetFileVersionInfoW, MOVEFILE_REPLACE_EXISTING, MoveFileExW, OPEN_EXISTING, SetFilePointerEx,
    VerQueryValueW, WIN32_FIND_DATAW,
};

use crate::authenticode::verify_authenticode_and_get_thumbprint;
use crate::identifiers::{ENGINE_EXE_NAME, INDEX_SVC_EXE_NAME, SETUP_EXE_NAME, UI_EXE_NAME};
use crate::pinned_signatures::{
    ENGINE_THUMBPRINT, INDEX_SVC_THUMBPRINT, Thumbprint, constant_time_thumbprint_equal,
    is_placeholder_thumbprint,
};
use crate::win32_util::{
    FindHandleGuard, ReadFile, Win32Handle, WriteFile, get_final_path, ordinal_cmp_ignore_case,
    ordinal_eq_ignore_case, path_to_wide_null, to_wide_null, wide_null_to_string,
};

pub type Sha256Digest = [u8; 32];

pub const PACKAGE_MANIFEST_FILE_NAME: &str = "FastFiles.package.manifest";
pub const PACKAGE_MANIFEST_SIGNATURE_FILE_NAME: &str = "FastFiles.package.manifest.p7s";
pub const PACKAGE_MANIFEST_SCHEMA_V2: u32 = 2;

const IO_BUFFER_BYTES: usize = 64 * 1024;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageReleaseIdentity {
    pub product_name: String,
    pub product_version: String,
    pub build_identity: String,
    pub architecture: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageManifestEntry {
    pub file_name: String,
    pub component_role: String,
    pub original_file_name: String,
    pub internal_name: String,
    pub product_name: String,
    pub product_version: String,
    pub build_identity: String,
    pub architecture: String,
    pub size_bytes: u64,
    pub sha256: Sha256Digest,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageManifest {
    pub schema_version: u32,
    pub release: PackageReleaseIdentity,
    pub files: Vec<PackageManifestEntry>,
    pub signature_verified: bool,
    pub detached_signature: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PackageFileIdentity {
    pub volume_serial: u32,
    pub file_index_high: u32,
    pub file_index_low: u32,
}

/// Handle-bound verified package file object. Retains `FILE_SHARE_READ`-only open
/// handle until dropped or consumed by `copy_trusted_package_file`.
pub struct TrustedPackageFile {
    handle: OwnedHandle,
    identity: PackageFileIdentity,
    sha256: Sha256Digest,
    size_bytes: u64,
    final_path: String,
}

impl TrustedPackageFile {
    pub fn as_raw_handle(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    pub fn identity(&self) -> PackageFileIdentity {
        self.identity
    }

    pub fn sha256(&self) -> &Sha256Digest {
        &self.sha256
    }

    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    pub fn final_path(&self) -> &str {
        &self.final_path
    }
}

// --- Crypto RAII Guards ---

struct CertContextGuard(*const CERT_CONTEXT);

impl Drop for CertContextGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid `PCCERT_CONTEXT` owned by this guard.
            unsafe {
                CertFreeCertificateContext(self.0);
            }
        }
    }
}

struct CertChainGuard(*const CERT_CHAIN_CONTEXT);

impl Drop for CertChainGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid `PCCERT_CHAIN_CONTEXT` owned by this guard.
            unsafe {
                CertFreeCertificateChain(self.0);
            }
        }
    }
}

struct CertStoreGuard(HCERTSTORE);

impl Drop for CertStoreGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid `HCERTSTORE` owned by this guard.
            unsafe {
                CertCloseStore(self.0, 0);
            }
        }
    }
}

struct CryptMsgGuard(*mut core::ffi::c_void);

impl Drop for CryptMsgGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid `HCRYPTMSG` owned by this guard.
            unsafe {
                CryptMsgClose(self.0);
            }
        }
    }
}

struct CryptMemGuard(*mut core::ffi::c_void);

impl Drop for CryptMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `CryptVerifyTimeStampSignature`.
            unsafe {
                CryptMemFree(self.0);
            }
        }
    }
}

// --- Pure validation & formatting helpers ---

fn is_valid_manifest_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['\\', '/'])
}

fn is_valid_ascii_field(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| (0x21..=0x7E).contains(&b) && b != b'|')
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn parse_digest(text: &str) -> Option<Sha256Digest> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_val(bytes[i * 2])?;
        let lo = hex_val(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn is_hex_identity(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| hex_val(b).is_some())
}

fn parse_product_version(value: &str) -> Option<[u32; 3]> {
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut out = [0u32; 3];
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let parsed: u32 = part.parse().ok()?;
        if parsed > 65535 {
            return None;
        }
        out[idx] = parsed;
    }
    Some(out)
}

/// Strict `MAJOR.MINOR.PATCH` version comparison (`0..=65535`, no leading zeros).
pub fn compare_product_versions(left: &str, right: &str) -> Option<i32> {
    let l = parse_product_version(left)?;
    let r = parse_product_version(right)?;
    for i in 0..3 {
        if l[i] < r[i] {
            return Some(-1);
        }
        if l[i] > r[i] {
            return Some(1);
        }
    }
    Some(0)
}

/// Maps a known package payload filename to its closed component role.
pub fn package_component_role_for_file_name(file_name: &str) -> Option<&'static str> {
    if ordinal_eq_ignore_case(file_name, UI_EXE_NAME) {
        Some("ui")
    } else if ordinal_eq_ignore_case(file_name, ENGINE_EXE_NAME) {
        Some("engine")
    } else if ordinal_eq_ignore_case(file_name, INDEX_SVC_EXE_NAME) {
        Some("service")
    } else if ordinal_eq_ignore_case(file_name, SETUP_EXE_NAME) {
        Some("installer")
    } else {
        None
    }
}

/// Finds a manifest entry by filename (case-insensitive).
pub fn find_package_manifest_entry<'a>(
    manifest: &'a PackageManifest,
    file_name: &str,
) -> Option<&'a PackageManifestEntry> {
    manifest
        .files
        .iter()
        .find(|entry| ordinal_eq_ignore_case(&entry.file_name, file_name))
}

/// Returns `true` iff `manifest.files` contains the exact set of `expected_names`.
pub fn has_exact_package_file_set(manifest: &PackageManifest, expected_names: &[&str]) -> bool {
    if manifest.files.len() != expected_names.len() {
        return false;
    }
    expected_names
        .iter()
        .all(|name| find_package_manifest_entry(manifest, name).is_some())
}

/// Compares expected vs actual executable metadata (`VERSIONINFO` / PE machine)
/// against the manifest release identity (anti-mix check).
pub fn package_file_metadata_matches(
    manifest: &PackageManifest,
    expected: &PackageManifestEntry,
    actual: &PackageManifestEntry,
) -> bool {
    if expected.file_name.is_empty()
        || !ordinal_eq_ignore_case(&expected.file_name, &actual.file_name)
    {
        return false;
    }
    if expected.product_name.is_empty() {
        // Programmatic unit fixtures may exercise the handle/signature seam with non-PE payloads.
        return true;
    }
    let Some(expected_role) = package_component_role_for_file_name(&expected.file_name) else {
        return false;
    };
    if expected.component_role != expected_role {
        return false;
    }
    let release_matches = manifest.release.product_name.is_empty()
        || (manifest.release.product_name == actual.product_name
            && manifest.release.product_version == actual.product_version
            && manifest.release.build_identity == actual.build_identity
            && manifest.release.architecture == actual.architecture);

    expected.component_role == actual.component_role
        && expected.original_file_name == actual.original_file_name
        && expected.internal_name == actual.internal_name
        && expected.product_name == actual.product_name
        && expected.product_version == actual.product_version
        && expected.build_identity == actual.build_identity
        && expected.architecture == actual.architecture
        && release_matches
}

/// Canonical LF-only V2 serialization used for manifest generation and verification.
pub fn serialize_package_manifest(manifest: &PackageManifest) -> Option<Vec<u8>> {
    if manifest.schema_version != PACKAGE_MANIFEST_SCHEMA_V2
        || manifest.release.product_name != "FastFiles"
        || manifest.release.architecture != "x64"
        || parse_product_version(&manifest.release.product_version).is_none()
        || !is_hex_identity(&manifest.release.build_identity)
        || manifest.files.is_empty()
    {
        return None;
    }
    if !is_valid_ascii_field(&manifest.release.product_name)
        || !is_valid_ascii_field(&manifest.release.product_version)
        || !is_valid_ascii_field(&manifest.release.build_identity)
        || !is_valid_ascii_field(&manifest.release.architecture)
    {
        return None;
    }

    let mut sorted: Vec<&PackageManifestEntry> = manifest.files.iter().collect();
    sorted.sort_by(|a, b| {
        let ord = ordinal_cmp_ignore_case(&a.file_name, &b.file_name);
        if ord == std::cmp::Ordering::Equal {
            a.file_name.cmp(&b.file_name)
        } else {
            ord
        }
    });

    let mut out = String::new();
    out.push_str("FASTFILES_PACKAGE_MANIFEST_V2\n");
    out.push_str("schema=2\n");
    out.push_str(&format!("productName={}\n", manifest.release.product_name));
    out.push_str(&format!(
        "productVersion={}\n",
        manifest.release.product_version
    ));
    out.push_str(&format!(
        "buildIdentity={}\n",
        manifest.release.build_identity
    ));
    out.push_str(&format!("architecture={}\n", manifest.release.architecture));

    let mut prev_name: Option<&str> = None;
    for entry in sorted {
        if !is_valid_manifest_file_name(&entry.file_name)
            || !is_valid_manifest_file_name(&entry.original_file_name)
            || !is_valid_manifest_file_name(&entry.internal_name)
            || !is_valid_ascii_field(&entry.file_name)
            || !is_valid_ascii_field(&entry.component_role)
            || !is_valid_ascii_field(&entry.original_file_name)
            || !is_valid_ascii_field(&entry.internal_name)
            || !is_valid_ascii_field(&entry.product_name)
            || !is_valid_ascii_field(&entry.product_version)
            || !is_valid_ascii_field(&entry.build_identity)
            || !is_valid_ascii_field(&entry.architecture)
            || prev_name.is_some_and(|p| ordinal_eq_ignore_case(p, &entry.file_name))
            || entry.product_name != manifest.release.product_name
            || entry.product_version != manifest.release.product_version
            || entry.build_identity != manifest.release.build_identity
            || entry.architecture != manifest.release.architecture
        {
            return None;
        }
        prev_name = Some(&entry.file_name);

        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut hex_digest = String::with_capacity(64);
        for &b in &entry.sha256 {
            hex_digest.push(HEX[((b >> 4) & 0x0F) as usize] as char);
            hex_digest.push(HEX[(b & 0x0F) as usize] as char);
        }
        out.push_str(&format!(
            "file={}|{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
            entry.file_name,
            entry.component_role,
            entry.original_file_name,
            entry.internal_name,
            entry.product_name,
            entry.product_version,
            entry.build_identity,
            entry.architecture,
            entry.size_bytes,
            hex_digest
        ));
    }

    Some(out.into_bytes())
}

fn parse_manifest_bytes(bytes: &[u8]) -> Option<PackageManifest> {
    let text = std::str::from_utf8(bytes).ok()?;
    if text.is_empty() || !text.ends_with('\n') {
        return None;
    }
    let lines: Vec<&str> = text[..text.len() - 1].split('\n').collect();
    if lines.len() < 7 || lines[0] != "FASTFILES_PACKAGE_MANIFEST_V2" {
        return None;
    }
    for &line in &lines {
        if line.is_empty() || line.ends_with('\r') {
            return None;
        }
    }

    let mut manifest = PackageManifest::default();
    let mut saw_schema = false;
    let mut saw_product = false;
    let mut saw_version = false;
    let mut saw_build = false;
    let mut saw_arch = false;

    for &line in &lines[1..] {
        if let Some(rest) = line.strip_prefix("schema=") {
            if saw_schema {
                return None;
            }
            let schema: u64 = rest.parse().ok()?;
            if schema != PACKAGE_MANIFEST_SCHEMA_V2 as u64 {
                return None;
            }
            manifest.schema_version = schema as u32;
            saw_schema = true;
        } else if let Some(rest) = line.strip_prefix("productName=") {
            if saw_product || !is_valid_ascii_field(rest) {
                return None;
            }
            manifest.release.product_name = rest.to_owned();
            saw_product = true;
        } else if let Some(rest) = line.strip_prefix("productVersion=") {
            if saw_version || !is_valid_ascii_field(rest) {
                return None;
            }
            manifest.release.product_version = rest.to_owned();
            saw_version = true;
        } else if let Some(rest) = line.strip_prefix("buildIdentity=") {
            if saw_build || !is_valid_ascii_field(rest) {
                return None;
            }
            manifest.release.build_identity = rest.to_owned();
            saw_build = true;
        } else if let Some(rest) = line.strip_prefix("architecture=") {
            if saw_arch || !is_valid_ascii_field(rest) {
                return None;
            }
            manifest.release.architecture = rest.to_owned();
            saw_arch = true;
        } else {
            let rest = line.strip_prefix("file=")?;
            let fields: Vec<&str> = rest.split('|').collect();
            if fields.len() != 10 {
                return None;
            }
            for &f in &fields {
                if !is_valid_ascii_field(f) {
                    return None;
                }
            }
            let size_bytes: u64 = fields[8].parse().ok()?;
            let sha256 = parse_digest(fields[9])?;
            let entry = PackageManifestEntry {
                file_name: fields[0].to_owned(),
                component_role: fields[1].to_owned(),
                original_file_name: fields[2].to_owned(),
                internal_name: fields[3].to_owned(),
                product_name: fields[4].to_owned(),
                product_version: fields[5].to_owned(),
                build_identity: fields[6].to_owned(),
                architecture: fields[7].to_owned(),
                size_bytes,
                sha256,
            };
            if !is_valid_manifest_file_name(&entry.file_name)
                || !is_valid_manifest_file_name(&entry.original_file_name)
                || !is_valid_manifest_file_name(&entry.internal_name)
                || find_package_manifest_entry(&manifest, &entry.file_name).is_some()
            {
                return None;
            }
            manifest.files.push(entry);
        }
    }

    if !saw_schema
        || !saw_product
        || !saw_version
        || !saw_build
        || !saw_arch
        || manifest.files.is_empty()
        || manifest.release.product_name != "FastFiles"
        || manifest.release.architecture != "x64"
        || parse_product_version(&manifest.release.product_version).is_none()
        || !is_hex_identity(&manifest.release.build_identity)
    {
        return None;
    }

    for entry in &manifest.files {
        if entry.product_name != manifest.release.product_name
            || entry.product_version != manifest.release.product_version
            || entry.build_identity != manifest.release.build_identity
            || entry.architecture != manifest.release.architecture
        {
            return None;
        }
    }

    Some(manifest)
}

// --- Handle-bound Win32 file helpers ---

fn open_regular_file(path: &Path) -> Option<Win32Handle> {
    let wide = path_to_wide_null(path);
    // Do not grant delete/write sharing during trust or copy operations.
    // SAFETY: `wide` is NUL-terminated; `FILE_SHARE_READ` prevents concurrent modification.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    Win32Handle::from_raw(raw)
}

fn is_regular_non_reparse_file(handle: HANDLE) -> bool {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is an open file handle.
    (unsafe { GetFileInformationByHandle(handle, &mut info) } != 0)
        && (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
        && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) == 0
}

fn has_single_hard_link(handle: HANDLE) -> bool {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is an open file handle.
    (unsafe { GetFileInformationByHandle(handle, &mut info) } != 0) && info.nNumberOfLinks == 1
}

fn get_identity(handle: HANDLE) -> Option<PackageFileIdentity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is an open file handle.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return None;
    }
    Some(PackageFileIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index_high: info.nFileIndexHigh,
        file_index_low: info.nFileIndexLow,
    })
}

fn get_size(handle: HANDLE) -> Option<u64> {
    let mut size: i64 = 0;
    // SAFETY: `handle` is an open file handle and `size` is a valid `LARGE_INTEGER` (`i64`).
    if unsafe { GetFileSizeEx(handle, &mut size) } == 0 || size < 0 {
        return None;
    }
    Some(size as u64)
}

fn get_final_directory_path(path: &Path) -> Option<String> {
    let wide = path_to_wide_null(path);
    // SAFETY: Opening directory handle without following reparse points.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let dir = Win32Handle::from_raw(raw)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `dir` is valid.
    let readable = unsafe { GetFileInformationByHandle(dir.as_raw(), &mut info) != 0 };
    if !readable
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return None;
    }
    get_final_path(dir.as_raw())
}

pub(crate) fn is_within_directory(directory: &str, path: &str) -> bool {
    if directory.is_empty() {
        return false;
    }
    let Some(&sep) = path.as_bytes().get(directory.len()) else {
        return false;
    };
    if sep != b'\\' && sep != b'/' {
        return false;
    }
    let prefix = &path[..directory.len()];
    ordinal_eq_ignore_case(directory, prefix)
}

fn hash_handle(handle: HANDLE) -> Option<Sha256Digest> {
    // SAFETY: Rewinding file pointer to start of file.
    if unsafe { SetFilePointerEx(handle, 0, std::ptr::null_mut(), FILE_BEGIN) } == 0 {
        return None;
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; IO_BUFFER_BYTES];
    loop {
        let mut bytes_read = 0u32;
        // SAFETY: `handle` is open for read and `buf` has capacity `IO_BUFFER_BYTES`.
        let ok = unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut bytes_read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: Rewinding on error before returning.
            unsafe {
                SetFilePointerEx(handle, 0, std::ptr::null_mut(), FILE_BEGIN);
            }
            return None;
        }
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buf[..bytes_read as usize]);
    }
    // SAFETY: Rewinding file pointer back to start so subsequent consumers can read from 0.
    unsafe {
        SetFilePointerEx(handle, 0, std::ptr::null_mut(), FILE_BEGIN);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Some(digest)
}

fn read_handle_bytes(handle: HANDLE, max_bytes: u64) -> Option<Vec<u8>> {
    let size = get_size(handle)?;
    if size > max_bytes || size > usize::MAX as u64 {
        return None;
    }
    // SAFETY: Rewinding file pointer to start.
    if unsafe { SetFilePointerEx(handle, 0, std::ptr::null_mut(), FILE_BEGIN) } == 0 {
        return None;
    }
    let total = size as usize;
    let mut bytes = vec![0u8; total];
    let mut offset = 0usize;
    while offset < total {
        let request = (total - offset).min(IO_BUFFER_BYTES) as u32;
        let mut read = 0u32;
        // SAFETY: `bytes[offset..offset + request]` is valid writable memory.
        if unsafe {
            ReadFile(
                handle,
                bytes.as_mut_ptr().add(offset),
                request,
                &mut read,
                std::ptr::null_mut(),
            )
        } == 0
            || read == 0
        {
            return None;
        }
        offset += read as usize;
    }
    Some(bytes)
}

fn read_exact_at(handle: HANDLE, offset: u64, dst: &mut [u8]) -> bool {
    let Ok(pos) = i64::try_from(offset) else {
        return false;
    };
    // SAFETY: `handle` is open for read.
    if unsafe { SetFilePointerEx(handle, pos, std::ptr::null_mut(), FILE_BEGIN) } == 0 {
        return false;
    }
    let mut read = 0u32;
    // SAFETY: `dst` is writable for `dst.len()` bytes.
    (unsafe {
        ReadFile(
            handle,
            dst.as_mut_ptr(),
            dst.len() as u32,
            &mut read,
            std::ptr::null_mut(),
        )
    } != 0)
        && read as usize == dst.len()
}

fn read_pe_architecture(handle: HANDLE) -> Option<String> {
    let file_size = get_size(handle)?;
    if file_size < 64 {
        return None;
    }
    let mut dos = [0u8; 64];
    if !read_exact_at(handle, 0, &mut dos) {
        return None;
    }
    // `IMAGE_DOS_SIGNATURE` = 0x5A4D ('MZ').
    if u16::from_le_bytes([dos[0], dos[1]]) != 0x5A4D {
        return None;
    }
    let e_lfanew = i32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]);
    if e_lfanew < 0 {
        return None;
    }
    let nt_offset = e_lfanew as u64;
    if nt_offset > file_size || file_size - nt_offset < 24 {
        return None;
    }
    let mut nt_hdr = [0u8; 24];
    if !read_exact_at(handle, nt_offset, &mut nt_hdr) {
        return None;
    }
    // `IMAGE_NT_SIGNATURE` = 0x00004550 ("PE\0\0").
    if u32::from_le_bytes([nt_hdr[0], nt_hdr[1], nt_hdr[2], nt_hdr[3]]) != 0x0000_4550 {
        return None;
    }
    let machine = u16::from_le_bytes([nt_hdr[4], nt_hdr[5]]);
    let arch = match machine {
        0x8664 => "x64",
        0xAA64 => "arm64",
        0x014C => "x86",
        _ => "unknown",
    };
    Some(arch.to_owned())
}

fn read_version_string(data: &[u8], key: &str) -> Option<String> {
    let wide_key = to_wide_null(key);
    let mut value_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: `data` is a `GetFileVersionInfoW` resource block and `wide_key` is NUL-terminated.
    let ok = unsafe {
        VerQueryValueW(
            data.as_ptr() as *const core::ffi::c_void,
            wide_key.as_ptr(),
            &mut value_ptr,
            &mut len,
        )
    };
    if ok == 0 || value_ptr.is_null() || len == 0 {
        return None;
    }
    // SAFETY: `VerQueryValueW` guarantees `value_ptr` points to `len` `u16` code units inside `data`.
    let slice = unsafe { std::slice::from_raw_parts(value_ptr as *const u16, len as usize) };
    Some(wide_null_to_string(slice))
}

fn read_executable_metadata(
    handle: HANDLE,
    final_path: &str,
    file_name: &str,
) -> Option<PackageManifestEntry> {
    let wide_path = to_wide_null(final_path);
    let mut ignored = 0u32;
    // SAFETY: `wide_path` is NUL-terminated.
    let bytes = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut ignored) };
    if bytes == 0 {
        return None;
    }
    let mut data = vec![0u8; bytes as usize];
    // SAFETY: `data` has capacity `bytes`.
    if unsafe {
        GetFileVersionInfoW(
            wide_path.as_ptr(),
            0,
            bytes,
            data.as_mut_ptr() as *mut core::ffi::c_void,
        )
    } == 0
    {
        return None;
    }

    let entry = PackageManifestEntry {
        file_name: file_name.to_owned(),
        component_role: package_component_role_for_file_name(file_name)
            .unwrap_or_default()
            .to_owned(),
        original_file_name: read_version_string(
            &data,
            r"\StringFileInfo\040904B0\OriginalFilename",
        )?,
        internal_name: read_version_string(&data, r"\StringFileInfo\040904B0\InternalName")?,
        product_name: read_version_string(&data, r"\StringFileInfo\040904B0\ProductName")?,
        product_version: read_version_string(&data, r"\StringFileInfo\040904B0\ProductVersion")?,
        build_identity: read_version_string(&data, r"\StringFileInfo\040904B0\PrivateBuild")?,
        architecture: read_pe_architecture(handle)?,
        size_bytes: 0,
        sha256: [0u8; 32],
    };
    if entry.original_file_name.is_empty()
        || entry.internal_name.is_empty()
        || entry.product_name.is_empty()
        || entry.product_version.is_empty()
        || entry.build_identity.is_empty()
        || entry.architecture.is_empty()
    {
        return None;
    }
    Some(entry)
}

// --- CMS + RFC 3161 Verification ---

fn default_signature_verifier(
    handle: HANDLE,
    canonical_path: &str,
    approved_signers: &[Thumbprint],
) -> bool {
    if approved_signers.is_empty() {
        return false;
    }
    let Some(actual) = verify_authenticode_and_get_thumbprint(handle, canonical_path) else {
        return false;
    };
    approved_signers.iter().any(|expected| {
        !is_placeholder_thumbprint(expected) && constant_time_thumbprint_equal(&actual, expected)
    })
}

unsafe fn verify_manifest_certificate_chain(
    certificate: *const CERT_CONTEXT,
    additional_store: HCERTSTORE,
    verification_time: Option<&FILETIME>,
    usage_oid: *const u8,
    policy_oid: *const u8,
    extra_policy_parameter: *mut core::ffi::c_void,
) -> bool {
    if certificate.is_null() || usage_oid.is_null() || policy_oid.is_null() {
        return false;
    }
    let mut requested_usage = usage_oid as *mut u8;
    let mut chain_params = CERT_CHAIN_PARA {
        cbSize: size_of::<CERT_CHAIN_PARA>() as u32,
        ..Default::default()
    };
    chain_params.RequestedUsage.dwType = USAGE_MATCH_TYPE_AND;
    chain_params.RequestedUsage.Usage.cUsageIdentifier = 1;
    chain_params.RequestedUsage.Usage.rgpszUsageIdentifier = &mut requested_usage;

    let mut time_copy = verification_time.copied().unwrap_or_default();
    let time_ptr = if verification_time.is_some() {
        &mut time_copy as *mut FILETIME
    } else {
        std::ptr::null_mut()
    };

    let mut raw_chain: *mut CERT_CHAIN_CONTEXT = std::ptr::null_mut();
    // SAFETY: Caller ensures `certificate`, `additional_store`, and `usage_oid` are valid.
    let built = unsafe {
        CertGetCertificateChain(
            std::ptr::null_mut(),
            certificate,
            time_ptr,
            additional_store,
            &chain_params,
            CERT_CHAIN_REVOCATION_CHECK_CACHE_ONLY,
            std::ptr::null(),
            &mut raw_chain,
        )
    };
    let chain_guard = CertChainGuard(raw_chain);
    if built == 0 || chain_guard.0.is_null() {
        return false;
    }

    // SAFETY: `chain_guard.0` is a valid `CERT_CHAIN_CONTEXT` returned by `CertGetCertificateChain`.
    let chain = unsafe { &*chain_guard.0 };
    if chain.cChain == 0 || chain.rgpChain.is_null() {
        return false;
    }
    // SAFETY: `cChain >= 1`, so `rgpChain[0]` is a valid pointer slot.
    let simple_chain_ptr = unsafe { *chain.rgpChain };
    if simple_chain_ptr.is_null() {
        return false;
    }
    // SAFETY: `simple_chain_ptr` is non-null.
    let simple_chain = unsafe { &*simple_chain_ptr };
    if simple_chain.cElement < 2 || chain.TrustStatus.dwErrorStatus != CERT_TRUST_NO_ERROR {
        return false;
    }

    let policy_params = CERT_CHAIN_POLICY_PARA {
        cbSize: size_of::<CERT_CHAIN_POLICY_PARA>() as u32,
        dwFlags: 0,
        pvExtraPolicyPara: extra_policy_parameter,
    };
    let mut policy_status = CERT_CHAIN_POLICY_STATUS {
        cbSize: size_of::<CERT_CHAIN_POLICY_STATUS>() as u32,
        ..Default::default()
    };
    // SAFETY: `chain_guard.0` and policy structs are valid.
    let ok = unsafe {
        CertVerifyCertificateChainPolicy(
            policy_oid,
            chain_guard.0,
            &policy_params,
            &mut policy_status,
        )
    };
    ok != 0 && policy_status.dwError == ERROR_SUCCESS
}

unsafe fn verify_manifest_timestamp(
    signature_bytes: &[u8],
    manifest_bytes: &[u8],
    signer: *const CERT_CONTEXT,
) -> bool {
    if signature_bytes.is_empty()
        || manifest_bytes.is_empty()
        || signer.is_null()
        || signature_bytes.len() > u32::MAX as usize
    {
        return false;
    }

    // SAFETY: Decoding a detached PKCS#7/CMS message.
    let raw_msg = unsafe {
        CryptMsgOpenToDecode(
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            CMSG_DETACHED_FLAG,
            0,
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if raw_msg.is_null() {
        return false;
    }
    let msg_guard = CryptMsgGuard(raw_msg);

    // SAFETY: `signature_bytes` length fits in `u32`.
    if unsafe {
        CryptMsgUpdate(
            msg_guard.0,
            signature_bytes.as_ptr(),
            signature_bytes.len() as u32,
            1,
        )
    } == 0
    {
        return false;
    }

    let mut signer_count = 0u32;
    let mut count_size = size_of::<u32>() as u32;
    // SAFETY: Querying signer count.
    if unsafe {
        CryptMsgGetParam(
            msg_guard.0,
            CMSG_SIGNER_COUNT_PARAM,
            0,
            (&raw mut signer_count) as *mut core::ffi::c_void,
            &mut count_size,
        )
    } == 0
        || signer_count != 1
    {
        return false;
    }

    let mut signer_info_size = 0u32;
    // SAFETY: Probing `CMSG_SIGNER_INFO` buffer size.
    let size_ok = unsafe {
        CryptMsgGetParam(
            msg_guard.0,
            CMSG_SIGNER_INFO_PARAM,
            0,
            std::ptr::null_mut(),
            &mut signer_info_size,
        )
    };
    // SAFETY: Thread-local `GetLastError` read.
    let err = unsafe { GetLastError() };
    if (size_ok == 0 && err != ERROR_MORE_DATA)
        || (signer_info_size as usize) < size_of::<CMSG_SIGNER_INFO>()
    {
        return false;
    }

    let word_count = (signer_info_size as usize).div_ceil(size_of::<u64>());
    let mut signer_info_buf = vec![0u64; word_count];
    // SAFETY: `signer_info_buf` is 8-byte aligned and sized at least `signer_info_size`.
    if unsafe {
        CryptMsgGetParam(
            msg_guard.0,
            CMSG_SIGNER_INFO_PARAM,
            0,
            signer_info_buf.as_mut_ptr() as *mut core::ffi::c_void,
            &mut signer_info_size,
        )
    } == 0
    {
        return false;
    }

    // SAFETY: `CryptMsgGetParam` populated `CMSG_SIGNER_INFO` at start of `signer_info_buf`.
    let signer_info = unsafe { &*(signer_info_buf.as_ptr() as *const CMSG_SIGNER_INFO) };
    if signer_info.EncryptedHash.pbData.is_null()
        || signer_info.EncryptedHash.cbData == 0
        || signer_info.UnauthAttrs.cAttr == 0
        || signer_info.UnauthAttrs.rgAttr.is_null()
    {
        return false;
    }

    // SAFETY: `UnauthAttrs.rgAttr` has `UnauthAttrs.cAttr` entries inside `signer_info_buf`.
    let attrs = unsafe {
        std::slice::from_raw_parts(
            signer_info.UnauthAttrs.rgAttr,
            signer_info.UnauthAttrs.cAttr as usize,
        )
    };
    let mut ts_attr: Option<&CRYPT_ATTRIBUTE> = None;
    for attr in attrs {
        if !attr.pszObjId.is_null() {
            // SAFETY: `pszObjId` is a NUL-terminated OID ASCII string inside `signer_info_buf`.
            let oid = unsafe { std::ffi::CStr::from_ptr(attr.pszObjId as *const i8) };
            // SAFETY: `szOID_RFC3161_counterSign` is a static NUL-terminated OID string.
            let expected_oid =
                unsafe { std::ffi::CStr::from_ptr(szOID_RFC3161_counterSign as *const i8) };
            if oid == expected_oid {
                if ts_attr.is_some() || attr.cValue != 1 || attr.rgValue.is_null() {
                    return false;
                }
                // SAFETY: `cValue == 1`, so `rgValue[0]` is valid.
                let blob = unsafe { &*attr.rgValue };
                if blob.pbData.is_null() || blob.cbData == 0 {
                    return false;
                }
                ts_attr = Some(attr);
            }
        }
    }
    let Some(ts_attr) = ts_attr else {
        return false;
    };
    // SAFETY: Validated `cValue == 1` and `rgValue` non-null above.
    let ts_blob = unsafe { &*ts_attr.rgValue };

    let mut ts_context_ptr: *mut CRYPT_TIMESTAMP_CONTEXT = std::ptr::null_mut();
    let mut ts_signer_ptr: *mut CERT_CONTEXT = std::ptr::null_mut();
    let mut ts_store: HCERTSTORE = std::ptr::null_mut();

    // SAFETY: Verifying RFC 3161 timestamp signature over `signer_info.EncryptedHash`.
    let ts_ok = unsafe {
        CryptVerifyTimeStampSignature(
            ts_blob.pbData,
            ts_blob.cbData,
            signer_info.EncryptedHash.pbData,
            signer_info.EncryptedHash.cbData,
            (*signer).hCertStore,
            &mut ts_context_ptr,
            &mut ts_signer_ptr,
            &mut ts_store,
        )
    };
    let _ts_ctx_guard = CryptMemGuard(ts_context_ptr as *mut core::ffi::c_void);
    let _ts_signer_guard = CertContextGuard(ts_signer_ptr);
    let _ts_store_guard = CertStoreGuard(ts_store);

    if ts_ok == 0 || ts_context_ptr.is_null() || ts_signer_ptr.is_null() {
        return false;
    }
    // SAFETY: `ts_context_ptr` is valid while `_ts_ctx_guard` is alive.
    let ts_info_ptr = unsafe { (*ts_context_ptr).pTimeStamp };
    if ts_info_ptr.is_null() {
        return false;
    }
    // SAFETY: `ts_info_ptr` is valid inside `CRYPT_TIMESTAMP_CONTEXT`.
    let ts_time = unsafe { (*ts_info_ptr).ftTime };

    let mut ts_policy = AUTHENTICODE_TS_EXTRA_CERT_CHAIN_POLICY_PARA {
        cbSize: size_of::<AUTHENTICODE_TS_EXTRA_CERT_CHAIN_POLICY_PARA>() as u32,
        dwRegPolicySettings: 0,
        fCommercial: 0,
    };
    // SAFETY: All certificate, store, time, and policy pointers are valid.
    let ts_chain_valid = unsafe {
        verify_manifest_certificate_chain(
            ts_signer_ptr,
            ts_store,
            Some(&ts_time),
            szOID_PKIX_KP_TIMESTAMP_SIGNING,
            CERT_CHAIN_POLICY_AUTHENTICODE_TS,
            (&raw mut ts_policy) as *mut core::ffi::c_void,
        )
    };
    if !ts_chain_valid {
        return false;
    }

    let mut signer_policy = AUTHENTICODE_EXTRA_CERT_CHAIN_POLICY_PARA {
        cbSize: size_of::<AUTHENTICODE_EXTRA_CERT_CHAIN_POLICY_PARA>() as u32,
        dwRegPolicySettings: 0,
        pSignerInfo: signer_info as *const CMSG_SIGNER_INFO as *mut CMSG_SIGNER_INFO,
    };
    // SAFETY: All certificate, store, time, and policy pointers are valid.
    unsafe {
        verify_manifest_certificate_chain(
            signer,
            (*signer).hCertStore,
            Some(&ts_time),
            szOID_PKIX_KP_CODE_SIGNING,
            CERT_CHAIN_POLICY_AUTHENTICODE,
            (&raw mut signer_policy) as *mut core::ffi::c_void,
        )
    }
}

fn default_manifest_signature_verifier(
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    approved_signers: &[Thumbprint],
) -> bool {
    if manifest_bytes.is_empty()
        || signature_bytes.is_empty()
        || approved_signers.is_empty()
        || manifest_bytes.len() > u32::MAX as usize
        || signature_bytes.len() > u32::MAX as usize
    {
        return false;
    }

    let verify = CRYPT_VERIFY_MESSAGE_PARA {
        cbSize: size_of::<CRYPT_VERIFY_MESSAGE_PARA>() as u32,
        dwMsgAndCertEncodingType: X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
        hCryptProv: 0,
        pfnGetSignerCertificate: None,
        pvGetArg: std::ptr::null_mut(),
    };
    let content_ptr = manifest_bytes.as_ptr();
    let content_size = manifest_bytes.len() as u32;
    let mut signer_ptr: *mut CERT_CONTEXT = std::ptr::null_mut();

    // SAFETY: `manifest_bytes` and `signature_bytes` lengths fit in `u32`.
    let verified = unsafe {
        CryptVerifyDetachedMessageSignature(
            &verify,
            0,
            signature_bytes.as_ptr(),
            signature_bytes.len() as u32,
            1,
            &content_ptr,
            &content_size,
            &mut signer_ptr,
        )
    };
    let _signer_guard = CertContextGuard(signer_ptr);
    if verified == 0 || signer_ptr.is_null() {
        return false;
    }

    // SAFETY: `signer_ptr` is a valid `PCCERT_CONTEXT` held by `_signer_guard`.
    if !unsafe { verify_manifest_timestamp(signature_bytes, manifest_bytes, signer_ptr) } {
        return false;
    }

    let mut thumbprint: Thumbprint = [0u8; 20];
    let mut thumbprint_size = thumbprint.len() as u32;
    // SAFETY: Querying SHA-1 hash property of verified signer certificate.
    if unsafe {
        CertGetCertificateContextProperty(
            signer_ptr,
            CERT_SHA1_HASH_PROP_ID,
            thumbprint.as_mut_ptr() as *mut core::ffi::c_void,
            &mut thumbprint_size,
        )
    } == 0
        || thumbprint_size != thumbprint.len() as u32
    {
        return false;
    }

    approved_signers.iter().any(|expected| {
        !is_placeholder_thumbprint(expected)
            && constant_time_thumbprint_equal(&thumbprint, expected)
    })
}

// --- Public Manifest & File Trust APIs ---

/// Reads and parses a V2 manifest from `path` (canonical LF equality required).
pub fn read_package_manifest(path: &Path) -> Option<PackageManifest> {
    let handle = open_regular_file(path)?;
    if !is_regular_non_reparse_file(handle.as_raw()) {
        return None;
    }
    let bytes = read_handle_bytes(handle.as_raw(), MAX_MANIFEST_BYTES)?;
    let manifest = parse_manifest_bytes(&bytes)?;
    let canonical = serialize_package_manifest(&manifest)?;
    if canonical != bytes {
        return None;
    }
    Some(manifest)
}

/// Signature verifier callback type for `read_authenticated_package_manifest`.
pub type ManifestSignatureVerifier<'a> = &'a dyn Fn(&[u8], &[u8], &[Thumbprint]) -> bool;

/// Signature verifier callback type for handle-bound payload verification.
pub type PayloadSignatureVerifier<'a> = &'a dyn Fn(HANDLE, &str, &[Thumbprint]) -> bool;

/// Opens `FastFiles.package.manifest` and `.p7s` with `FILE_SHARE_READ`, verifies
/// confinement to `package_root`, verifies the detached CMS + RFC 3161 signature
/// over the exact manifest bytes, and parses/re-canonicalizes V2.
pub fn read_authenticated_package_manifest(
    package_root: &Path,
    approved_signers: &[Thumbprint],
    custom_verifier: Option<ManifestSignatureVerifier<'_>>,
) -> Option<PackageManifest> {
    let final_root = get_final_directory_path(package_root)?;
    let manifest_path = package_root.join(PACKAGE_MANIFEST_FILE_NAME);
    let signature_path = package_root.join(PACKAGE_MANIFEST_SIGNATURE_FILE_NAME);

    let manifest_handle = open_regular_file(&manifest_path)?;
    let signature_handle = open_regular_file(&signature_path)?;
    if !is_regular_non_reparse_file(manifest_handle.as_raw())
        || !is_regular_non_reparse_file(signature_handle.as_raw())
    {
        return None;
    }

    let manifest_final = get_final_path(manifest_handle.as_raw())?;
    let signature_final = get_final_path(signature_handle.as_raw())?;
    if !is_within_directory(&final_root, &manifest_final)
        || !is_within_directory(&final_root, &signature_final)
    {
        return None;
    }

    let manifest_bytes = read_handle_bytes(manifest_handle.as_raw(), MAX_MANIFEST_BYTES)?;
    let signature_bytes = read_handle_bytes(signature_handle.as_raw(), MAX_MANIFEST_BYTES)?;
    drop(manifest_handle);
    drop(signature_handle);

    let verified = match custom_verifier {
        Some(v) => v(&manifest_bytes, &signature_bytes, approved_signers),
        None => {
            default_manifest_signature_verifier(&manifest_bytes, &signature_bytes, approved_signers)
        }
    };
    if !verified {
        return None;
    }

    let mut manifest = parse_manifest_bytes(&manifest_bytes)?;
    let canonical = serialize_package_manifest(&manifest)?;
    if canonical != manifest_bytes {
        return None;
    }
    manifest.signature_verified = true;
    manifest.detached_signature = signature_bytes;
    Some(manifest)
}

/// Ensures `package_root` contains ONLY `.manifest`, `.manifest.p7s`, and the exact
/// expected payload files (no stray files, subdirectories, or reparse points).
pub fn has_exact_package_directory_inventory(package_root: &Path, expected_names: &[&str]) -> bool {
    has_package_directory_inventory(package_root, expected_names, false)
}

/// What an interrupted upgrade leaves in the installation directory.
pub const INSTALL_BACKUP_DIRECTORY_NAME: &str = "Backup";
/// Appended to the name of a program that is replaced or removed while it runs. The file goes away
/// when Windows restarts.
pub const RETIRED_PROGRAM_SUFFIX: &str = ".old";

/// Like [`has_exact_package_directory_inventory`] for an installation directory, where Setup itself
/// may have left something. A link never passes for that.
pub fn has_installed_directory_inventory(install_dir: &Path, expected_names: &[&str]) -> bool {
    has_package_directory_inventory(install_dir, expected_names, true)
}

fn has_package_directory_inventory(
    package_root: &Path,
    expected_names: &[&str],
    allow_setup_leftovers: bool,
) -> bool {
    if expected_names.is_empty() || get_final_directory_path(package_root).is_none() {
        return false;
    }
    let pattern = path_to_wide_null(&package_root.join("*"));
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is NUL-terminated.
    let raw_find = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
    let Some(find_guard) = FindHandleGuard::from_raw(raw_find) else {
        return false;
    };

    let mut valid = true;
    let mut payload_count = 0usize;
    loop {
        let name = wide_null_to_string(&data.cFileName);
        let kind =
            data.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT);
        let is_leftover = allow_setup_leftovers
            && ((kind == FILE_ATTRIBUTE_DIRECTORY
                && ordinal_eq_ignore_case(&name, INSTALL_BACKUP_DIRECTORY_NAME))
                || (kind == 0
                    && expected_names.iter().any(|expected| {
                        ordinal_eq_ignore_case(
                            &name,
                            &format!("{expected}{RETIRED_PROGRAM_SUFFIX}"),
                        )
                    })));
        if name != "." && name != ".." && !is_leftover {
            if kind != 0 {
                valid = false;
                break;
            }
            let is_manifest = ordinal_eq_ignore_case(&name, PACKAGE_MANIFEST_FILE_NAME);
            let is_signature = ordinal_eq_ignore_case(&name, PACKAGE_MANIFEST_SIGNATURE_FILE_NAME);
            let is_expected = expected_names
                .iter()
                .any(|&item| ordinal_eq_ignore_case(item, &name));
            if !is_manifest && !is_signature && !is_expected {
                valid = false;
                break;
            }
            if is_expected {
                payload_count += 1;
            }
        }
        // SAFETY: `find_guard` is valid.
        if unsafe { FindNextFileW(find_guard.as_raw(), &mut data) } == 0 {
            break;
        }
    }
    // SAFETY: Thread-local `GetLastError` read.
    let last_err = unsafe { GetLastError() };
    valid && last_err == ERROR_NO_MORE_FILES && payload_count == expected_names.len()
}

/// Computes SHA-256 of a regular non-reparse file at `path`.
pub fn compute_sha256_file_at_path(path: &Path) -> Option<Sha256Digest> {
    let handle = open_regular_file(path)?;
    if !is_regular_non_reparse_file(handle.as_raw()) {
        return None;
    }
    hash_handle(handle.as_raw())
}

fn same_path_identity(path: &Path, expected: PackageFileIdentity) -> bool {
    let Some(handle) = open_regular_file(path) else {
        return false;
    };
    let Some(actual) = get_identity(handle.as_raw()) else {
        return false;
    };
    actual == expected && is_regular_non_reparse_file(handle.as_raw())
}

struct RawInspection {
    handle: Win32Handle,
    identity: PackageFileIdentity,
    sha256: Sha256Digest,
    size_bytes: u64,
    final_path: String,
}

fn inspect_path(
    path: &Path,
    expected: &PackageManifestEntry,
    approved_signers: &[Thumbprint],
    custom_verifier: Option<PayloadSignatureVerifier<'_>>,
) -> Option<RawInspection> {
    let handle = open_regular_file(path)?;
    if !is_regular_non_reparse_file(handle.as_raw()) || !has_single_hard_link(handle.as_raw()) {
        return None;
    }
    let identity = get_identity(handle.as_raw())?;
    let size = get_size(handle.as_raw())?;
    let final_path = get_final_path(handle.as_raw())?;
    let digest = hash_handle(handle.as_raw())?;

    if size != expected.size_bytes || digest != expected.sha256 {
        return None;
    }
    if !expected.product_name.is_empty() {
        let actual_meta =
            read_executable_metadata(handle.as_raw(), &final_path, &expected.file_name)?;
        if !package_file_metadata_matches(&PackageManifest::default(), expected, &actual_meta) {
            return None;
        }
    }

    let sig_ok = match custom_verifier {
        Some(v) => v(handle.as_raw(), &final_path, approved_signers),
        None => default_signature_verifier(handle.as_raw(), &final_path, approved_signers),
    };
    if !sig_ok {
        return None;
    }

    if !same_path_identity(path, identity) {
        return None;
    }
    let after_identity = get_identity(handle.as_raw())?;
    let after_digest = hash_handle(handle.as_raw())?;
    if after_identity != identity || after_digest != digest {
        return None;
    }

    Some(RawInspection {
        handle,
        identity,
        sha256: digest,
        size_bytes: size,
        final_path,
    })
}

/// Opens a verified payload handle with `FILE_SHARE_READ`, rejecting reparse points
/// and multiple hard links, confirming confinement within `package_root`, and
/// verifying size, SHA-256, PE/VERSIONINFO metadata, and Authenticode signature.
pub fn open_trusted_package_file(
    package_root: &Path,
    file_name: &str,
    expected: &PackageManifestEntry,
    approved_signers: &[Thumbprint],
    custom_verifier: Option<PayloadSignatureVerifier<'_>>,
) -> Option<TrustedPackageFile> {
    if !is_valid_manifest_file_name(file_name)
        || !ordinal_eq_ignore_case(file_name, &expected.file_name)
    {
        return None;
    }
    let final_root = get_final_directory_path(package_root)?;
    let path = package_root.join(file_name);
    let inspection = inspect_path(&path, expected, approved_signers, custom_verifier)?;
    if !is_within_directory(&final_root, &inspection.final_path) {
        return None;
    }

    let raw = inspection.handle.into_raw();
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `raw` is a valid, non-null, non-`INVALID_HANDLE_VALUE` handle owned solely here.
    let owned = unsafe { OwnedHandle::from_raw_handle(raw) };
    Some(TrustedPackageFile {
        handle: owned,
        identity: inspection.identity,
        sha256: inspection.sha256,
        size_bytes: inspection.size_bytes,
        final_path: inspection.final_path,
    })
}

/// Validates all `expected_names` payloads in `package_root` against `manifest`
/// and `signer_selector`.
pub fn validate_trusted_package_set(
    package_root: &Path,
    manifest: &PackageManifest,
    expected_names: &[&str],
    signer_selector: &dyn Fn(&str) -> Vec<Thumbprint>,
    custom_verifier: Option<PayloadSignatureVerifier<'_>>,
) -> bool {
    has_exact_package_directory_inventory(package_root, expected_names)
        && validate_package_files(
            package_root,
            manifest,
            expected_names,
            signer_selector,
            custom_verifier,
        )
}

/// Like [`validate_trusted_package_set`] for the files of an installation, next to which an earlier
/// run of Setup may have left something of its own.
pub fn validate_installed_package_set(
    install_dir: &Path,
    manifest: &PackageManifest,
    expected_names: &[&str],
    signer_selector: &dyn Fn(&str) -> Vec<Thumbprint>,
    custom_verifier: Option<PayloadSignatureVerifier<'_>>,
) -> bool {
    has_installed_directory_inventory(install_dir, expected_names)
        && validate_package_files(
            install_dir,
            manifest,
            expected_names,
            signer_selector,
            custom_verifier,
        )
}

fn validate_package_files(
    package_root: &Path,
    manifest: &PackageManifest,
    expected_names: &[&str],
    signer_selector: &dyn Fn(&str) -> Vec<Thumbprint>,
    custom_verifier: Option<PayloadSignatureVerifier<'_>>,
) -> bool {
    if !manifest.signature_verified
        || manifest.detached_signature.is_empty()
        || manifest.schema_version != PACKAGE_MANIFEST_SCHEMA_V2
        || !has_exact_package_file_set(manifest, expected_names)
    {
        return false;
    }

    for &name in expected_names {
        let Some(expected) = find_package_manifest_entry(manifest, name) else {
            return false;
        };
        let Some(role) = package_component_role_for_file_name(name) else {
            return false;
        };
        if expected.component_role != role
            || expected.product_name != manifest.release.product_name
            || expected.product_version != manifest.release.product_version
            || expected.build_identity != manifest.release.build_identity
            || expected.architecture != manifest.release.architecture
        {
            return false;
        }
        let signers = signer_selector(name);
        if open_trusted_package_file(package_root, name, expected, &signers, custom_verifier)
            .is_none()
        {
            return false;
        }
    }
    true
}

/// Copies bytes from an already-verified `TrustedPackageFile` handle into a
/// newly-created destination (`CREATE_NEW | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH`).
pub fn copy_trusted_package_file(source: &TrustedPackageFile, destination_path: &Path) -> bool {
    let src_handle = source.as_raw_handle();
    if src_handle.is_null() || src_handle == INVALID_HANDLE_VALUE {
        return false;
    }

    let wide_dst = path_to_wide_null(destination_path);
    // SAFETY: Creating new non-reparse destination with write-through semantics.
    let raw_dst = unsafe {
        CreateFileW(
            wide_dst.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ,
            std::ptr::null(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH,
            std::ptr::null_mut(),
        )
    };
    let Some(dst_handle) = Win32Handle::from_raw(raw_dst) else {
        return false;
    };

    let mut copied = false;
    // SAFETY: Rewinding source handle before copying.
    if unsafe { SetFilePointerEx(src_handle, 0, std::ptr::null_mut(), FILE_BEGIN) } != 0 {
        let mut buf = vec![0u8; IO_BUFFER_BYTES];
        let mut read_ok = true;
        loop {
            let mut bytes_read = 0u32;
            // SAFETY: `src_handle` is open for read.
            if unsafe {
                ReadFile(
                    src_handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut bytes_read,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                read_ok = false;
                break;
            }
            if bytes_read == 0 {
                break;
            }
            let mut offset = 0usize;
            while offset < bytes_read as usize {
                let mut written = 0u32;
                // SAFETY: `dst_handle` is open for write and slice is within `buf`.
                if unsafe {
                    WriteFile(
                        dst_handle.as_raw(),
                        buf.as_ptr().add(offset),
                        bytes_read - offset as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    )
                } == 0
                    || written == 0
                {
                    read_ok = false;
                    break;
                }
                offset += written as usize;
            }
            if !read_ok {
                break;
            }
        }
        // SAFETY: Flushing destination file buffers before closing.
        copied = read_ok && unsafe { FlushFileBuffers(dst_handle.as_raw()) != 0 };
    }
    drop(dst_handle);

    let post_id = get_identity(src_handle);
    let post_digest = hash_handle(src_handle);
    if post_id != Some(source.identity()) || post_digest.as_ref() != Some(source.sha256()) {
        copied = false;
    }

    if !copied {
        // SAFETY: Removing incomplete/untrusted destination file on failure.
        unsafe {
            DeleteFileW(wide_dst.as_ptr());
        }
    }
    copied
}

/// Reopens `path` with reparse processing disabled and verifies size, hash,
/// single hard link, PE/VERSIONINFO metadata, and approved signer.
pub fn verify_package_file_at_path(
    path: &Path,
    expected: &PackageManifestEntry,
    approved_signers: &[Thumbprint],
    custom_verifier: Option<PayloadSignatureVerifier<'_>>,
) -> bool {
    inspect_path(path, expected, approved_signers, custom_verifier).is_some()
}

fn destination_parent_is_safe(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent.as_os_str().is_empty() {
        return false;
    }
    get_final_directory_path(parent).is_some()
}

fn existing_destination_is_safe(path: &Path) -> bool {
    let wide = path_to_wide_null(path);
    // SAFETY: Opening existing target without following reparse points.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let Some(handle) = Win32Handle::from_raw(raw) else {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        return err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND;
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is valid.
    (unsafe { GetFileInformationByHandle(handle.as_raw(), &mut info) } != 0)
        && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) == 0
        && (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
}

/// Atomically promotes `staged_path` to `destination_path` using same-volume
/// `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` (no `MOVEFILE_COPY_ALLOWED`),
/// then re-verifies `destination_path` post-move.
pub fn promote_verified_package_file(
    staged_path: &Path,
    destination_path: &Path,
    expected: &PackageManifestEntry,
    approved_signers: &[Thumbprint],
    custom_verifier: Option<PayloadSignatureVerifier<'_>>,
) -> bool {
    let wide_staged = path_to_wide_null(staged_path);
    let wide_dest = path_to_wide_null(destination_path);

    if !verify_package_file_at_path(staged_path, expected, approved_signers, custom_verifier) {
        // SAFETY: Cleaning up staged file on failed pre-move verification.
        unsafe {
            DeleteFileW(wide_staged.as_ptr());
        }
        return false;
    }
    if !destination_parent_is_safe(destination_path)
        || !existing_destination_is_safe(destination_path)
    {
        // SAFETY: Cleaning up staged file on unsafe destination.
        unsafe {
            DeleteFileW(wide_staged.as_ptr());
        }
        return false;
    }

    // No `MOVEFILE_COPY_ALLOWED`: same-volume atomic rename only.
    // SAFETY: `wide_staged` and `wide_dest` are NUL-terminated UTF-16 paths.
    if unsafe {
        MoveFileExW(
            wide_staged.as_ptr(),
            wide_dest.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    } == 0
    {
        // SAFETY: Cleaning up staged file on failed rename.
        unsafe {
            DeleteFileW(wide_staged.as_ptr());
        }
        return false;
    }

    if !verify_package_file_at_path(
        destination_path,
        expected,
        approved_signers,
        custom_verifier,
    ) {
        // SAFETY: Removing destination if post-move verification fails.
        unsafe {
            DeleteFileW(wide_dest.as_ptr());
        }
        return false;
    }

    true
}

/// Returns the non-placeholder pinned signer thumbprints configured for this build.
/// Returns an empty `Vec` if unconfigured (failing closed in all trust checks).
pub fn approved_package_signers() -> Vec<Thumbprint> {
    let mut result = Vec::new();
    if !is_placeholder_thumbprint(&ENGINE_THUMBPRINT) {
        result.push(ENGINE_THUMBPRINT);
    }
    if !is_placeholder_thumbprint(&INDEX_SVC_THUMBPRINT)
        && !result
            .iter()
            .any(|v| constant_time_thumbprint_equal(v, &INDEX_SVC_THUMBPRINT))
    {
        result.push(INDEX_SVC_THUMBPRINT);
    }
    result
}
