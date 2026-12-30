//! Locale-independent ordinal Windows path comparison and prefix normalization.

use std::cmp::Ordering;

use crate::win32_io::compare_string_ordinal;

#[inline(always)]
const fn ascii_upper_u16(ch: u16) -> u16 {
    if ch >= b'a' as u16 && ch <= b'z' as u16 {
        ch - 32
    } else {
        ch
    }
}

/// Compares two UTF-16 Windows paths ordinally, case-insensitively.
///
/// Uses a pure-Rust ASCII uppercase fast path and falls back to Win32
/// `CompareStringOrdinal` on the first non-ASCII code unit (`>= 0x80`) for
/// exact Windows ordinal parity.
#[must_use]
pub fn compare_windows_path_u16(left: &[u16], right: &[u16]) -> Ordering {
    let min_len = left.len().min(right.len());
    for i in 0..min_len {
        let a = left[i];
        let b = right[i];
        if (a | b) >= 0x80 {
            return compare_string_ordinal(&left[i..], &right[i..], true);
        }
        let ua = ascii_upper_u16(a);
        let ub = ascii_upper_u16(b);
        if ua != ub {
            return ua.cmp(&ub);
        }
    }
    left.len().cmp(&right.len())
}

/// Returns `true` if two UTF-16 Windows paths are ordinally equal (case-insensitive).
#[must_use]
pub fn windows_path_equal_u16(left: &[u16], right: &[u16]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    for i in 0..left.len() {
        let a = left[i];
        let b = right[i];
        if (a | b) >= 0x80 {
            return compare_string_ordinal(&left[i..], &right[i..], true) == Ordering::Equal;
        }
        if ascii_upper_u16(a) != ascii_upper_u16(b) {
            return false;
        }
    }
    true
}

/// Returns `true` if two UTF-8 Windows paths are ordinally equal (case-insensitive).
#[must_use]
pub fn windows_path_equal(left: &str, right: &str) -> bool {
    let lb = left.as_bytes();
    let rb = right.as_bytes();
    let min_len = lb.len().min(rb.len());
    for i in 0..min_len {
        let a = lb[i];
        let b = rb[i];
        if (a | b) >= 0x80 {
            let l: Vec<u16> = left[i..].encode_utf16().collect();
            let r: Vec<u16> = right[i..].encode_utf16().collect();
            return windows_path_equal_u16(&l, &r);
        }
        if !a.eq_ignore_ascii_case(&b) {
            return false;
        }
    }
    lb.len() == rb.len()
}

/// Returns what follows `prefix` in `path` when `path` starts with it (ordinal, case-insensitive).
///
/// Names may hold any character, so the length of `prefix` need not be a character boundary of
/// `path`, and two spellings that differ in case can take a different number of UTF-8 bytes. They
/// always take the same number of UTF-16 units.
#[must_use]
pub fn strip_windows_path_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if let Some(head) = path.get(..prefix.len())
        && windows_path_equal(head, prefix)
    {
        return Some(&path[prefix.len()..]);
    }
    if path.is_ascii() || prefix.is_ascii() {
        return None;
    }
    let mut units = prefix.encode_utf16().count();
    let mut end = 0usize;
    for ch in path.chars() {
        if units == 0 {
            break;
        }
        units = units.checked_sub(ch.len_utf16())?;
        end += ch.len_utf8();
    }
    (units == 0 && windows_path_equal(&path[..end], prefix)).then(|| &path[end..])
}

/// Locale-independent ordinal ordering over UTF-8 Windows paths.
#[must_use]
pub fn compare_windows_path(left: &str, right: &str) -> Ordering {
    let lb = left.as_bytes();
    let rb = right.as_bytes();
    let min_len = lb.len().min(rb.len());
    for i in 0..min_len {
        let a = lb[i];
        let b = rb[i];
        if (a | b) >= 0x80 {
            let l: Vec<u16> = left[i..].encode_utf16().collect();
            let r: Vec<u16> = right[i..].encode_utf16().collect();
            return compare_windows_path_u16(&l, &r);
        }
        let ua = a.to_ascii_uppercase();
        let ub = b.to_ascii_uppercase();
        if ua != ub {
            return ua.cmp(&ub);
        }
    }
    lb.len().cmp(&rb.len())
}

/// Returns `true` if `left < right` under Windows ordinal case-insensitive comparison.
#[must_use]
pub fn case_insensitive_path_less(left: &str, right: &str) -> bool {
    compare_windows_path(left, right) == Ordering::Less
}

/// Returns `true` if `left < right` under Windows ordinal case-insensitive comparison (UTF-16).
#[must_use]
pub fn case_insensitive_path_less_u16(left: &[u16], right: &[u16]) -> bool {
    compare_windows_path_u16(left, right) == Ordering::Less
}

const fn is_ascii_alpha_u16(ch: u16) -> bool {
    (ch >= b'A' as u16 && ch <= b'Z' as u16) || (ch >= b'a' as u16 && ch <= b'z' as u16)
}

const fn is_drive_root_u16(value: &[u16]) -> bool {
    value.len() == 3
        && is_ascii_alpha_u16(value[0])
        && value[1] == b':' as u16
        && value[2] == b'\\' as u16
}

/// Normalizes a UTF-16 Windows path for prefix/descendant matching:
/// `/` -> `\`, strips `\\?\UNC\` -> `\\` and `\\?\<Alpha>:` -> `<Alpha>:`,
/// collapses consecutive `\`, and strips trailing `\` except `X:\` and `\\`.
#[must_use]
pub fn normalize_windows_path_for_prefix_match_u16(path: &[u16]) -> Vec<u16> {
    if path.is_empty() {
        return Vec::new();
    }
    const SLASH: u16 = b'/' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    const COLON: u16 = b':' as u16;
    const QMARK: u16 = b'?' as u16;
    // `\\?\UNC\`
    const UNC_PREFIX: [u16; 8] = [
        BACKSLASH,
        BACKSLASH,
        QMARK,
        BACKSLASH,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        BACKSLASH,
    ];
    // `\\?\`
    const EXT_PREFIX: [u16; 4] = [BACKSLASH, BACKSLASH, QMARK, BACKSLASH];

    let converted: Vec<u16> = path
        .iter()
        .map(|&ch| if ch == SLASH { BACKSLASH } else { ch })
        .collect();

    let stripped = if converted.len() >= 8 && windows_path_equal_u16(&converted[..8], &UNC_PREFIX) {
        let mut s = Vec::with_capacity(2 + converted.len() - 8);
        s.push(BACKSLASH);
        s.push(BACKSLASH);
        s.extend_from_slice(&converted[8..]);
        s
    } else if converted.len() >= 6
        && converted[..4] == EXT_PREFIX
        && is_ascii_alpha_u16(converted[4])
        && converted[5] == COLON
        && (converted.len() == 6 || converted[6] == BACKSLASH)
    {
        converted[4..].to_vec()
    } else {
        converted
    };

    let is_unc = stripped.len() >= 2 && stripped[0] == BACKSLASH && stripped[1] == BACKSLASH;
    let mut collapsed = Vec::with_capacity(stripped.len());
    let mut index = 0usize;
    if is_unc {
        collapsed.push(BACKSLASH);
        collapsed.push(BACKSLASH);
        index = 2;
    }
    for &ch in &stripped[index..] {
        if ch == BACKSLASH && collapsed.last() == Some(&BACKSLASH) {
            continue;
        }
        collapsed.push(ch);
    }

    while collapsed.len() > 1
        && collapsed.last() == Some(&BACKSLASH)
        && !is_drive_root_u16(&collapsed)
    {
        if is_unc && collapsed.len() == 2 {
            break;
        }
        collapsed.pop();
    }
    collapsed
}

/// Normalizes a UTF-8 Windows path for prefix/descendant matching.
#[must_use]
pub fn normalize_windows_path_for_prefix_match(path: &str) -> String {
    let units: Vec<u16> = path.encode_utf16().collect();
    let normalized = normalize_windows_path_for_prefix_match_u16(&units);
    String::from_utf16_lossy(&normalized)
}

/// Returns `true` if `candidate_path` is the same as or a component-boundary descendant of `root_path` (UTF-16).
#[must_use]
pub fn is_same_or_descendant_windows_path_u16(candidate_path: &[u16], root_path: &[u16]) -> bool {
    let candidate = normalize_windows_path_for_prefix_match_u16(candidate_path);
    let root = normalize_windows_path_for_prefix_match_u16(root_path);
    if candidate.is_empty() || root.is_empty() || candidate.len() < root.len() {
        return false;
    }
    if candidate.len() == root.len() {
        return windows_path_equal_u16(&candidate, &root);
    }
    const BACKSLASH: u16 = b'\\' as u16;
    if root.last() != Some(&BACKSLASH) && candidate[root.len()] != BACKSLASH {
        return false;
    }
    windows_path_equal_u16(&candidate[..root.len()], &root)
}

/// Returns `true` if `candidate_path` is the same as or a component-boundary descendant of `root_path`.
#[must_use]
pub fn is_same_or_descendant_windows_path(candidate_path: &str, root_path: &str) -> bool {
    let cand: Vec<u16> = candidate_path.encode_utf16().collect();
    let root: Vec<u16> = root_path.encode_utf16().collect();
    is_same_or_descendant_windows_path_u16(&cand, &root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_and_descendant_component_boundaries() {
        assert_eq!(
            normalize_windows_path_for_prefix_match(r"\\?\C:\Users//Alice\"),
            r"C:\Users\Alice"
        );
        assert_eq!(
            normalize_windows_path_for_prefix_match(r"\\?\UNC\Srv\Share\Sub\"),
            r"\\Srv\Share\Sub"
        );
        assert_eq!(normalize_windows_path_for_prefix_match(r"C:\"), r"C:\");
        assert_eq!(normalize_windows_path_for_prefix_match(""), "");

        assert!(is_same_or_descendant_windows_path(
            r"c:\work\sub\file.txt",
            r"C:\Work"
        ));
        assert!(is_same_or_descendant_windows_path(
            r"\\?\C:\Work\",
            "c:/work"
        ));
        assert!(!is_same_or_descendant_windows_path(
            r"C:\Work2\file.txt",
            r"C:\Work"
        ));
        assert!(!is_same_or_descendant_windows_path("", r"C:\Work"));
    }

    #[test]
    fn prefixes_are_compared_without_splitting_characters() {
        let strip = strip_windows_path_prefix;
        assert_eq!(strip(r"C:\Work\a", r"c:\WORK"), Some(r"\a"));
        assert_eq!(strip(r"C:\Work", r"C:\Work"), Some(""));
        assert_eq!(strip(r"C:\W", r"C:\Work"), None);
        // The prefix ends inside a character of the path.
        assert_eq!(strip(r"D:\日本語", "D:\\abc\\"), None);
        assert_eq!(strip(r"D:\写真\a.jpg", "\\\\?\\UNC\\"), None);
        assert_eq!(strip(r"D:\ФОТО\a", r"d:\фото"), Some(r"\a"));
        // U+023A takes two bytes and its lower case, U+2C65, three.
        assert_eq!(strip("D:\\\u{2C65}\\a", "D:\\\u{23A}"), Some(r"\a"));
        assert_eq!(strip("D:\\\u{23A}\\a", "D:\\\u{2C65}"), Some(r"\a"));
        assert_eq!(strip("\u{1F600}", "\u{e9}"), None);
    }

    #[test]
    fn ordinal_case_insensitive_ordering() {
        assert!(windows_path_equal(r"C:\Temp\File.txt", r"c:\temp\file.TXT"));
        assert!(case_insensitive_path_less(r"C:\a", r"C:\B"));
        assert!(!case_insensitive_path_less(r"C:\a", r"C:\A"));
    }

    #[test]
    fn ascii_fast_path_matches_win32_ordinal_on_ascii_and_unicode() {
        let samples = [
            "",
            "a",
            "A",
            "z",
            "Z",
            "[",
            "_",
            "`",
            "{",
            r"C:\Users\Alice\Document.TXT",
            r"c:\users\alice\document.txt",
            r"C:\Users\café\file.rs",
            r"c:\users\CAFÉ\FILE.RS",
            r"C:\Users\ß\test",
            r"C:\Users\SS\test",
            r"C:\Users\Übung",
            r"C:\Users\übung",
            r"C:\Users\Жизнь",
            r"c:\users\жизнь",
        ];
        for &a in &samples {
            let au: Vec<u16> = a.encode_utf16().collect();
            for &b in &samples {
                let bu: Vec<u16> = b.encode_utf16().collect();
                let expected = compare_string_ordinal(&au, &bu, true);
                assert_eq!(
                    compare_windows_path_u16(&au, &bu),
                    expected,
                    "u16: {a:?} vs {b:?}"
                );
                assert_eq!(compare_windows_path(a, b), expected, "str: {a:?} vs {b:?}");
                assert_eq!(
                    windows_path_equal_u16(&au, &bu),
                    expected == Ordering::Equal,
                    "eq_u16: {a:?} vs {b:?}"
                );
                assert_eq!(
                    windows_path_equal(a, b),
                    expected == Ordering::Equal,
                    "eq_str: {a:?} vs {b:?}"
                );
            }
        }
    }
}
