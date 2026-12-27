//! Single source of truth for Search Size-on-Disk wording (`SearchResultMetadata.h`).

#[must_use]
pub fn search_allocated_size_text<F>(
    allocated_size_bytes: u64,
    allocated_size_known: bool,
    format: F,
) -> String
where
    F: FnOnce(u64) -> String,
{
    if !allocated_size_known {
        return "Size on disk unknown".to_owned();
    }
    format!("{} on disk", format(allocated_size_bytes))
}
