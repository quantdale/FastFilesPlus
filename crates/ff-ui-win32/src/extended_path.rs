//! Extended-length Win32 path helpers (`ExtendedPath.h`).

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

pub use ff_ui_core::explorer_types::{extended_length_path, strip_extended_length_prefix};

/// Converts `path` to an extended-length (`\\?\` / `\\?\UNC\`) NUL-terminated UTF-16 buffer.
#[must_use]
pub fn extended_length_path_wide(path: &str) -> Vec<u16> {
    let ext = extended_length_path(path);
    OsStr::new(&ext)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Strips `\\?\` or `\\?\UNC\` prefixes and encodes to a NUL-terminated UTF-16 buffer.
#[must_use]
pub fn strip_extended_length_prefix_wide(path: &str) -> Vec<u16> {
    let stripped = strip_extended_length_prefix(path);
    OsStr::new(&stripped)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Converts a [`Path`] to an extended-length NUL-terminated UTF-16 buffer.
#[must_use]
pub fn extended_length_path_from_os(path: &Path) -> Vec<u16> {
    extended_length_path_wide(&path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::from_wide_null;

    #[test]
    fn extended_and_stripped_paths_round_trip() {
        let ext = extended_length_path_wide("C:/Folder/Sub/file.txt");
        assert_eq!(from_wide_null(&ext), r"\\?\C:\Folder\Sub\file.txt");

        let unc = extended_length_path_wide(r"\\server\share\dir");
        assert_eq!(from_wide_null(&unc), r"\\?\UNC\server\share\dir");

        let stripped_local = strip_extended_length_prefix_wide(r"\\?\C:\Folder\file.txt");
        assert_eq!(from_wide_null(&stripped_local), r"C:\Folder\file.txt");

        let stripped_unc = strip_extended_length_prefix_wide(r"\\?\UNC\server\share\dir");
        assert_eq!(from_wide_null(&stripped_unc), r"\\server\share\dir");
    }

    /// The prefix checks compare the first 4 or 8 characters; a path whose own
    /// character spans that byte offset must not be cut inside it.
    #[test]
    fn non_ascii_paths_are_extended_and_stripped() {
        for path in [
            r"D:\写真",
            r"D:\Документы\отчёт.txt",
            r"C:\ü",
            r"\\é",
            "日本語",
            "é",
        ] {
            assert_eq!(strip_extended_length_prefix(path), path);
            let ext = extended_length_path(path);
            assert_eq!(strip_extended_length_prefix(&ext), path, "{ext}");
        }
    }
}
