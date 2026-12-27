//! Windows-aware path helpers for drive, UNC, and `\\?\` extended-length spellings.

use crate::needle::ordinal_equal;

fn is_drive_path(path: &str) -> Option<(usize, char)> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let root_len = if bytes.len() >= 3 { 3 } else { 2 };
        let letter = (bytes[0] as char).to_ascii_uppercase();
        return Some((root_len, letter));
    }
    if bytes.len() >= 6
        && (bytes.starts_with(br"\\?\") || bytes.starts_with(b"//?/"))
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && (bytes.len() == 6 || bytes[6] == b'\\' || bytes[6] == b'/')
    {
        let root_len = if bytes.len() >= 7 { 7 } else { 6 };
        let letter = (bytes[4] as char).to_ascii_uppercase();
        return Some((root_len, letter));
    }
    None
}

fn share_boundary(path: &str, prefix_len: usize) -> Option<usize> {
    if path.len() <= prefix_len {
        return None;
    }
    let bytes = path.as_bytes();
    let server_rel = bytes[prefix_len..]
        .iter()
        .position(|&b| b == b'\\' || b == b'/')?;
    let server_end = prefix_len + server_rel;
    if server_end + 1 >= bytes.len() {
        return None;
    }
    let share_rel = bytes[server_end + 1..]
        .iter()
        .position(|&b| b == b'\\' || b == b'/');
    Some(match share_rel {
        Some(pos) => server_end + 1 + pos,
        None => path.len(),
    })
}

fn is_extended_unc(path: &str) -> bool {
    let Some(prefix) = path.as_bytes().get(..8) else {
        return false;
    };
    prefix.eq_ignore_ascii_case(br"\\?\UNC\") || prefix.eq_ignore_ascii_case(b"//?/UNC/")
}

fn is_unc(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2
        && ((bytes[0] == b'\\' && bytes[1] == b'\\') || (bytes[0] == b'/' && bytes[1] == b'/'))
        && !is_extended_unc(path)
}

fn trim_trailing_separators(path: &str) -> &str {
    let bytes = path.as_bytes();
    let mut end = bytes.len();
    while end > 1 && (bytes[end - 1] == b'\\' || bytes[end - 1] == b'/') {
        end -= 1;
    }
    &path[..end]
}

fn is_root(path: &str) -> bool {
    if let Some((drive_root_len, _)) = is_drive_path(path) {
        return path.len() == drive_root_len;
    }
    if is_extended_unc(path) {
        return share_boundary(path, 8) == Some(path.len());
    }
    if is_unc(path) {
        return share_boundary(path, 2) == Some(path.len());
    }
    false
}

fn canonical_volume_root(path: &str) -> String {
    let value = trim_trailing_separators(path);
    if let Some((_, drive_letter)) = is_drive_path(value) {
        return format!("{drive_letter}:");
    }
    if is_extended_unc(value) {
        let Some(boundary) = share_boundary(value, 8) else {
            return String::new();
        };
        let mut root = String::with_capacity(2 + boundary - 8);
        root.push_str(r"\\");
        root.push_str(&value[8..boundary].replace('/', r"\"));
        return root;
    }
    if is_unc(value) {
        let Some(boundary) = share_boundary(value, 2) else {
            return String::new();
        };
        return value[..boundary].replace('/', r"\");
    }
    match value.find(['\\', '/']) {
        Some(sep) => value[..sep].to_string(),
        None => value.to_string(),
    }
}

/// Returns the parent directory of `path`, or an empty string if `path` is empty,
/// has no parent separator, or is already a drive/UNC root.
#[must_use]
pub fn parent_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let value = trim_trailing_separators(path);
    if is_root(value) {
        return String::new();
    }
    let Some(separator) = value.rfind(['\\', '/']) else {
        return String::new();
    };
    if let Some((drive_root_len, _)) = is_drive_path(value)
        && separator + 1 == drive_root_len
    {
        return value[..drive_root_len].to_string();
    }
    if is_extended_unc(value) {
        match share_boundary(value, 8) {
            Some(boundary) if separator >= boundary => {}
            _ => return String::new(),
        }
    } else if is_unc(value) {
        match share_boundary(value, 2) {
            Some(boundary) if separator >= boundary => {}
            _ => return String::new(),
        }
    }
    value[..separator].to_string()
}

/// Returns the final component of `path`, preserving root paths verbatim.
#[must_use]
pub fn leaf_name(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let value = trim_trailing_separators(path);
    if is_root(path) || is_root(value) {
        return path.to_string();
    }
    match value.rfind(['\\', '/']) {
        Some(sep) => value[sep + 1..].to_string(),
        None => value.to_string(),
    }
}

/// Returns `true` when `left` and `right` refer to the same canonical drive or UNC share.
#[must_use]
pub fn same_volume(left: &str, right: &str) -> bool {
    let left_root = canonical_volume_root(left);
    let right_root = canonical_volume_root(right);
    if left_root.is_empty() || right_root.is_empty() {
        return false;
    }
    ordinal_equal(&left_root, &right_root)
}

/// Returns a deterministic volume identifier for `path`.
///
/// Drive paths return the uppercase ASCII drive letter code (e.g. `b'C' as i64`).
/// UNC paths return a deterministic FNV-1a 64-bit hash over lowercased UTF-16 units.
#[must_use]
pub fn volume_id(path: &str) -> i64 {
    let root = canonical_volume_root(path);
    let bytes = root.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' {
        return i64::from(bytes[0]);
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for unit in root.encode_utf16() {
        let lower = if (b'A' as u16..=b'Z' as u16).contains(&unit) {
            unit + (b'a' as u16 - b'A' as u16)
        } else {
            unit
        };
        for byte in lower.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_unc_and_extended_length_roots() {
        assert_eq!(parent_path(r"C:\Users\Alice\file.txt"), r"C:\Users\Alice");
        assert_eq!(parent_path(r"C:\Users\"), r"C:\");
        assert_eq!(parent_path(r"C:\"), "");
        assert_eq!(parent_path(r"\\?\C:\"), "");
        assert_eq!(parent_path(r"\\?\C:\Dir\Sub"), r"\\?\C:\Dir");
        assert_eq!(parent_path(r"\\server\share"), "");
        assert_eq!(parent_path(r"\\server\share\sub"), r"\\server\share");
        assert_eq!(parent_path(r"\\?\UNC\server\share"), "");
        assert_eq!(
            parent_path(r"\\?\UNC\server\share\sub"),
            r"\\?\UNC\server\share"
        );

        assert_eq!(leaf_name(r"C:\Users\Alice\"), "Alice");
        assert_eq!(leaf_name(r"C:\"), r"C:\");
        assert_eq!(leaf_name(r"\\server\share"), r"\\server\share");

        assert!(same_volume(r"c:\a\b", r"\\?\C:\x\y"));
        assert!(!same_volume(r"C:\a", r"D:\a"));
        assert!(same_volume(r"\\Srv\Share\a", r"\\?\UNC\srv\share\b"));
        assert_eq!(volume_id(r"c:\foo"), volume_id(r"\\?\C:\bar"));
    }

    #[test]
    fn edge_cases_forward_slashes_and_relative_paths() {
        assert_eq!(parent_path(""), "");
        assert_eq!(parent_path("file.txt"), "");
        assert_eq!(leaf_name(""), "");
        assert_eq!(leaf_name("file.txt"), "file.txt");
        assert_eq!(parent_path("C:/Users/Alice"), "C:/Users");
        assert_eq!(parent_path("C:/Users/"), "C:/");
        assert!(!same_volume("", r"C:\a"));
        assert!(!same_volume(r"\\server", r"\\server\share"));
    }
}
