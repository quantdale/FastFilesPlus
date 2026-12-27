//! Symmetric peer image-path verification (`FastFilesEngine` <-> `FastFilesIndexSvc`).

use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::GetFullPathNameW;

use crate::win32_util::{ordinal_eq_ignore_case, path_to_wide_null, wide_null_to_string};

fn normalize_path_namespace(path: String) -> String {
    const EXTENDED_UNC_PREFIX: &str = r"\\?\UNC\";
    const EXTENDED_PATH_PREFIX: &str = r"\\?\";
    if let Some(rest) = path.strip_prefix(EXTENDED_UNC_PREFIX) {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = path.strip_prefix(EXTENDED_PATH_PREFIX) {
        return rest.to_owned();
    }
    path
}

fn full_path_name(path: &Path) -> Option<String> {
    let wide = path_to_wide_null(path);
    let mut buf = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `buf` has capacity `buf.len()` `u16` elements.
    let len = unsafe {
        GetFullPathNameW(
            wide.as_ptr(),
            buf.len() as u32,
            buf.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    Some(wide_null_to_string(&buf[..len as usize]))
}

/// Case-insensitive check that `process_image_path`'s parent directory is
/// exactly `expected_install_dir` (after canonicalizing both and normalizing
/// `\\?\` / `\\?\UNC\` namespaces) and its file name matches `expected_file_name`.
pub fn is_expected_installed_binary(
    process_image_path: &Path,
    expected_install_dir: &Path,
    expected_file_name: &str,
) -> bool {
    if process_image_path.as_os_str().is_empty()
        || expected_install_dir.as_os_str().is_empty()
        || expected_file_name.is_empty()
    {
        return false;
    }

    let Some(canon_path) = full_path_name(process_image_path) else {
        return false;
    };
    let Some(canon_dir) = full_path_name(expected_install_dir) else {
        return false;
    };

    let full_path = normalize_path_namespace(canon_path);
    let mut dir = normalize_path_namespace(canon_dir);
    if dir.ends_with('\\') || dir.ends_with('/') {
        dir.pop();
    }

    let Some(last_slash) = full_path.rfind(['\\', '/']) else {
        return false;
    };
    let file_dir = &full_path[..last_slash];
    let file_name = &full_path[last_slash + 1..];

    ordinal_eq_ignore_case(file_dir, &dir) && ordinal_eq_ignore_case(file_name, expected_file_name)
}
