//! Deterministic, TOCTOU-hardened `FastFilesEngine.exe` discovery & signature verification
//! (`EngineDiscovery.h/.cpp`).

use std::path::{Path, PathBuf};

use ff_setup::authenticode::{
    verify_authenticode_and_get_thumbprint, verify_authenticode_and_get_thumbprint_at_path,
    verify_pinned_signature, verify_pinned_signature_handle,
};
use ff_setup::identifiers::ENGINE_EXE_NAME;
use ff_setup::pinned_signatures::{ENGINE_THUMBPRINT, Thumbprint, is_placeholder_thumbprint};
use ff_ui_win32::guards::OwnedHandle;
use ff_ui_win32::util::{from_wide, to_wide_null};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileAttributesW,
    GetFileInformationByHandle, GetFinalPathNameByHandleW, GetFullPathNameW, GetLongPathNameW,
    INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, VOLUME_NAME_DOS,
};
use windows_core::PCWSTR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineExecutableValidationStatus {
    Accepted,
    NotRegularFile,
    CanonicalPathRejected,
    Unsigned,
    SignatureMismatch,
    PinsUnconfigured,
}

impl EngineExecutableValidationStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::NotRegularFile => "not-regular-file",
            Self::CanonicalPathRejected => "canonical-path-rejected",
            Self::Unsigned => "unsigned",
            Self::SignatureMismatch => "signature-mismatch",
            Self::PinsUnconfigured => "pins-unconfigured",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineExecutableValidation {
    pub status: EngineExecutableValidationStatus,
    pub canonical_path: String,
    pub signer_thumbprint: Option<Thumbprint>,
}

impl Default for EngineExecutableValidation {
    fn default() -> Self {
        Self {
            status: EngineExecutableValidationStatus::NotRegularFile,
            canonical_path: String::new(),
            signer_thumbprint: None,
        }
    }
}

impl EngineExecutableValidation {
    #[must_use]
    pub const fn accepted(&self) -> bool {
        matches!(self.status, EngineExecutableValidationStatus::Accepted)
    }
}

fn ui_directory(ui_executable_path: &str) -> &str {
    match ui_executable_path.rfind(['\\', '/']) {
        Some(pos) => &ui_executable_path[..pos],
        None => "",
    }
}

fn append_candidate(candidates: &mut Vec<String>, candidate: String) {
    if candidate.is_empty() {
        return;
    }
    if !candidates
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&candidate))
    {
        candidates.push(candidate);
    }
}

fn full_path_name(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let wide = to_wide_null(path);
    let mut buf = vec![0u16; 1024];
    for _ in 0..3 {
        // SAFETY: `wide` is NUL-terminated UTF-16 and `buf` has valid mutable capacity.
        let len = unsafe { GetFullPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf), None) };
        if len == 0 {
            return None;
        }
        let len_usize = len as usize;
        if len_usize < buf.len() {
            return Some(from_wide(&buf[..len_usize]));
        }
        buf.resize(len_usize + 1, 0);
    }
    None
}

fn long_path_or_original(path: &str) -> String {
    let wide = to_wide_null(path);
    let mut buf = vec![0u16; 1024];
    for _ in 0..3 {
        // SAFETY: `wide` is NUL-terminated UTF-16 and `buf` has valid mutable capacity.
        let len = unsafe { GetLongPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf)) };
        if len == 0 {
            return path.to_owned();
        }
        let len_usize = len as usize;
        if len_usize < buf.len() {
            return from_wide(&buf[..len_usize]);
        }
        buf.resize(len_usize + 1, 0);
    }
    path.to_owned()
}

fn normalize_path_for_comparison(path: &str) -> String {
    let mut norm = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path.to_owned()
    };
    while norm.len() > 3 && (norm.ends_with('\\') || norm.ends_with('/')) {
        norm.pop();
    }
    norm
}

/// Deterministic `FastFilesEngine.exe` discovery candidates (never searches `PATH`).
#[must_use]
pub fn engine_discovery_candidates(ui_executable_path: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let ui_dir = ui_directory(ui_executable_path);
    if !ui_dir.is_empty() {
        // 1. Same directory as UI executable (installed or flat Cargo target dir).
        append_candidate(&mut candidates, format!(r"{ui_dir}\{ENGINE_EXE_NAME}"));

        // 2. Sibling development directories (`..\engine\` or `..\..\engine\<Config>\`).
        let sibling = format!(r"{ui_dir}\..\engine\{ENGINE_EXE_NAME}");
        if let Some(norm) = full_path_name(&sibling) {
            append_candidate(&mut candidates, norm);
        }
        if let Some(pos) = ui_dir.rfind(['\\', '/']) {
            let config_name = &ui_dir[pos + 1..];
            if !config_name.is_empty() && config_name != "." && config_name != ".." {
                let multi = format!(r"{ui_dir}\..\..\engine\{config_name}\{ENGINE_EXE_NAME}");
                if let Some(norm) = full_path_name(&multi) {
                    append_candidate(&mut candidates, norm);
                }
            }
        }
    }

    // 3. Installer layout: `%ProgramFiles%\FastFiles`.
    if let Ok(mut pf) = std::env::var("ProgramFiles") {
        while pf.len() > 3 && (pf.ends_with('\\') || pf.ends_with('/')) {
            pf.pop();
        }
        if !pf.is_empty() {
            append_candidate(
                &mut candidates,
                format!(r"{pf}\FastFiles\{ENGINE_EXE_NAME}"),
            );
        }
    }

    // 4. Local user-staged layout: `%LOCALAPPDATA%\Programs\FastFilesPlus` then `FastFiles`.
    if let Ok(mut lad) = std::env::var("LOCALAPPDATA") {
        while lad.len() > 3 && (lad.ends_with('\\') || lad.ends_with('/')) {
            lad.pop();
        }
        if !lad.is_empty() {
            append_candidate(
                &mut candidates,
                format!(r"{lad}\Programs\FastFilesPlus\{ENGINE_EXE_NAME}"),
            );
            append_candidate(
                &mut candidates,
                format!(r"{lad}\Programs\FastFiles\{ENGINE_EXE_NAME}"),
            );
        }
    }

    candidates
}

/// Returns `true` when `path` names an existing regular (non-directory) file.
#[must_use]
pub fn is_valid_engine_executable(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let wide = to_wide_null(path);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0
}

fn canonical_path_if_unchanged(
    path: &str,
    lock_file: bool,
) -> Option<(String, Option<OwnedHandle>)> {
    let wide = to_wide_null(path);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES
        || (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
        || (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return None;
    }

    let access = if lock_file {
        windows::Win32::Foundation::GENERIC_READ.0 | FILE_READ_ATTRIBUTES.0
    } else {
        FILE_READ_ATTRIBUTES.0
    };
    let share = if lock_file {
        FILE_SHARE_READ
    } else {
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    };
    let flags = if lock_file {
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT
    } else {
        FILE_ATTRIBUTE_NORMAL
    };

    // SAFETY: Opening `path` with explicit share/reparse flags to prevent TOCTOU replacement.
    let raw_handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            access,
            share,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
        .ok()?
    };
    let handle = OwnedHandle::from_raw(raw_handle)?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is a valid open file handle.
    let ok = unsafe { GetFileInformationByHandle(handle.as_raw(), &mut info).is_ok() };
    if !ok
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return None;
    }

    let mut buf = vec![0u16; 1024];
    let mut final_path = None;
    for _ in 0..3 {
        // SAFETY: `handle` is a valid open file handle and `buf` has valid mutable capacity.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                handle.as_raw(),
                &mut buf,
                windows::Win32::Storage::FileSystem::GETFINALPATHNAMEBYHANDLE_FLAGS(
                    FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0,
                ),
            )
        };
        if len == 0 {
            return None;
        }
        let len_usize = len as usize;
        if len_usize < buf.len() {
            final_path = Some(from_wide(&buf[..len_usize]));
            break;
        }
        buf.resize(len_usize + 1, 0);
    }
    let final_path = final_path?;

    let full = full_path_name(path)?;
    let expected_norm = normalize_path_for_comparison(&long_path_or_original(&full));
    let actual_norm = normalize_path_for_comparison(&final_path);
    if !expected_norm.eq_ignore_ascii_case(&actual_norm) {
        return None;
    }

    if lock_file {
        Some((final_path, Some(handle)))
    } else {
        Some((final_path, None))
    }
}

/// Validates a candidate executable path without retaining a file lock.
#[must_use]
pub fn validate_engine_executable(path: &str) -> EngineExecutableValidation {
    let mut result = EngineExecutableValidation::default();
    if !is_valid_engine_executable(path) {
        return result;
    }
    let Some((canonical_path, _)) = canonical_path_if_unchanged(path, false) else {
        result.status = EngineExecutableValidationStatus::CanonicalPathRejected;
        return result;
    };
    result.canonical_path = canonical_path;

    let path_obj = Path::new(path);
    result.signer_thumbprint = verify_authenticode_and_get_thumbprint_at_path(path_obj);
    if verify_pinned_signature(path_obj, &ENGINE_THUMBPRINT) {
        result.status = EngineExecutableValidationStatus::Accepted;
    } else if result.signer_thumbprint.is_none() {
        result.status = EngineExecutableValidationStatus::Unsigned;
    } else if is_placeholder_thumbprint(&ENGINE_THUMBPRINT) {
        result.status = EngineExecutableValidationStatus::PinsUnconfigured;
    } else {
        result.status = EngineExecutableValidationStatus::SignatureMismatch;
    }
    result
}

/// Validates `path` and retains a read-only, no-write/no-delete-share `OwnedHandle`
/// across `CreateProcessW` to close the path-to-launch TOCTOU window.
#[must_use]
pub fn validate_and_lock_engine_executable(
    path: &str,
) -> (EngineExecutableValidation, Option<OwnedHandle>) {
    let mut result = EngineExecutableValidation::default();
    if !is_valid_engine_executable(path) {
        return (result, None);
    }
    let Some((canonical_path, locked_handle)) = canonical_path_if_unchanged(path, true) else {
        result.status = EngineExecutableValidationStatus::CanonicalPathRejected;
        return (result, None);
    };
    let Some(handle) = locked_handle else {
        result.status = EngineExecutableValidationStatus::CanonicalPathRejected;
        return (result, None);
    };

    result.canonical_path = canonical_path.clone();
    let raw_sys_handle: *mut std::ffi::c_void = handle.as_raw().0;
    result.signer_thumbprint =
        verify_authenticode_and_get_thumbprint(raw_sys_handle, &canonical_path);

    if verify_pinned_signature_handle(raw_sys_handle, &canonical_path, &ENGINE_THUMBPRINT) {
        result.status = EngineExecutableValidationStatus::Accepted;
    } else if result.signer_thumbprint.is_none() {
        result.status = EngineExecutableValidationStatus::Unsigned;
    } else if is_placeholder_thumbprint(&ENGINE_THUMBPRINT) {
        result.status = EngineExecutableValidationStatus::PinsUnconfigured;
    } else {
        result.status = EngineExecutableValidationStatus::SignatureMismatch;
    }

    (result, Some(handle))
}

/// Returns `true` when `candidate_path` is the local UI-directory or sibling dev build binary.
#[must_use]
pub fn is_local_ui_or_sibling_candidate(ui_exe_path: &str, candidate_path: &str) -> bool {
    let ui_dir = ui_directory(ui_exe_path);
    if ui_dir.is_empty() {
        return false;
    }
    let norm_lexical = |p: &str| -> String {
        let resolved = full_path_name(p).unwrap_or_else(|| p.to_owned());
        normalize_path_for_comparison(&resolved)
    };
    let norm_cand = norm_lexical(candidate_path);
    let same_dir = norm_lexical(&format!(r"{ui_dir}\{ENGINE_EXE_NAME}"));
    let sibling_dir = norm_lexical(&format!(r"{ui_dir}\..\engine\{ENGINE_EXE_NAME}"));
    if norm_cand.eq_ignore_ascii_case(&same_dir) || norm_cand.eq_ignore_ascii_case(&sibling_dir) {
        return true;
    }
    if let Some(pos) = ui_dir.rfind(['\\', '/']) {
        let config_name = &ui_dir[pos + 1..];
        if !config_name.is_empty() && config_name != "." && config_name != ".." {
            let multi = norm_lexical(&format!(
                r"{ui_dir}\..\..\engine\{config_name}\{ENGINE_EXE_NAME}"
            ));
            if norm_cand.eq_ignore_ascii_case(&multi) {
                return true;
            }
        }
    }
    if let Ok(mut lad) = std::env::var("LOCALAPPDATA") {
        while lad.len() > 3 && (lad.ends_with('\\') || lad.ends_with('/')) {
            lad.pop();
        }
        if !lad.is_empty() {
            let user_staged =
                norm_lexical(&format!(r"{lad}\Programs\FastFilesPlus\{ENGINE_EXE_NAME}"));
            if norm_cand.eq_ignore_ascii_case(&user_staged) {
                return true;
            }
        }
    }
    false
}

/// Helper converting a `HANDLE` placeholder when callers only check nullability.
#[allow(dead_code)]
fn _unused_handle_check(h: HANDLE, p: &Path) -> PathBuf {
    let _ = h;
    p.to_path_buf()
}
