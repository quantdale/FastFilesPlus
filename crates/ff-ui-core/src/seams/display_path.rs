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
