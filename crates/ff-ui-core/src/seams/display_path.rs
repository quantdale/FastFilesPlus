//! Display-only path normalization (`DisplayPath.h`).

#[must_use]
pub fn is_local_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
    {
        return true;
    }
    b.len() >= 7
        && path.starts_with("\\\\?\\")
        && b[4].is_ascii_alphabetic()
        && b[5] == b':'
        && (b[6] == b'\\' || b[6] == b'/')
}

#[must_use]
pub fn strip_display_path_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("\\\\?\\UNC\\") {
        return format!("\\\\{rest}");
    }
    if let Some(rest) = path.strip_prefix("\\\\?\\") {
        return rest.to_owned();
    }
    path.to_owned()
}

#[must_use]
pub fn normalize_display_path_with_resolver<F>(path: &str, mut resolver: F) -> String
where
    F: FnMut(&str) -> String,
{
    if path.is_empty() || !is_local_drive_path(path) || !path.contains('~') {
        return strip_display_path_prefix(path);
    }
    let resolved = resolver(path);
    if resolved.is_empty() {
        strip_display_path_prefix(path)
    } else {
        strip_display_path_prefix(&resolved)
    }
}

#[must_use]
pub fn raw_display_path_leaf(path: &str) -> String {
    let stripped = strip_display_path_prefix(path);
    let trimmed = stripped.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return stripped;
    }
    match trimmed.rfind(['\\', '/']) {
        Some(sep) => trimmed[sep + 1..].to_owned(),
        None => trimmed.to_owned(),
    }
}

#[must_use]
pub fn display_path_leaf_with_resolver<F>(path: &str, resolver: F) -> String
where
    F: FnMut(&str) -> String,
{
    raw_display_path_leaf(&normalize_display_path_with_resolver(path, resolver))
}

#[must_use]
pub fn normalize_path_derived_display_label<F>(
    label: &str,
    canonical_path: &str,
    mut resolver: F,
) -> String
where
    F: FnMut(&str) -> String,
{
    if label.is_empty() || label == canonical_path {
        return normalize_display_path_with_resolver(canonical_path, resolver);
    }
    if label == raw_display_path_leaf(canonical_path) {
        return display_path_leaf_with_resolver(canonical_path, &mut resolver);
    }
    label.to_owned()
}

/// Shortens a folder path for a narrow button: the drive and the last folder stay readable,
/// as in `D:\…\Photos`. Wide characters count double, so the result fits `max_columns`.
pub fn compact_path_label(path: &str, max_columns: usize) -> String {
    let columns = |text: &str| -> usize {
        text.chars()
            .map(|c| {
                if (c as u32) >= 0x1100 && c != '\u{2026}' {
                    2
                } else {
                    1
                }
            })
            .sum()
    };
    if columns(path) <= max_columns {
        return path.to_owned();
    }
    let trimmed = path.trim_end_matches('\\');
    let leaf = trimmed.rsplit('\\').next().unwrap_or(trimmed);
    let mut label = match trimmed.split_once('\\') {
        Some((drive, _)) if drive.ends_with(':') => format!("{drive}\\\u{2026}\\{leaf}"),
        _ => format!("\u{2026}\\{leaf}"),
    };
    if columns(&label) > max_columns {
        while columns(&label) + 1 > max_columns && label.pop().is_some() {}
        label.push('\u{2026}');
    }
    label
}

#[cfg(test)]
mod compact_label_tests {
    use super::compact_path_label;

    #[test]
    fn keeps_short_paths_and_shortens_long_ones() {
        assert_eq!(compact_path_label(r"D:\Photos", 22), r"D:\Photos");
        assert_eq!(
            compact_path_label(r"D:\one\two\three\four\Photos", 22),
            "D:\\\u{2026}\\Photos"
        );
        assert_eq!(
            compact_path_label(r"\\server\share\a long way down\Photos", 22),
            "\u{2026}\\Photos"
        );
        let long = compact_path_label(&format!(r"D:\a\{}", "x".repeat(80)), 22);
        assert_eq!(long.chars().count(), 22);
        assert!(long.ends_with('\u{2026}'));
        let wide = compact_path_label(&format!(r"D:\a\{}", "\u{65e5}".repeat(40)), 22);
        assert!(wide.chars().count() <= 14, "{wide}");
    }
}
