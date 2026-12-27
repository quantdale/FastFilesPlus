//! Overflow-free Storage percentage helper (`StoragePercentage.h`).

#[derive(Debug, Clone, PartialEq)]
pub struct StoragePercentage {
    pub known: bool,
    pub sort_key: f64,
    pub display: String,
}

impl Default for StoragePercentage {
    fn default() -> Self {
        Self {
            known: false,
            sort_key: 0.0,
            display: "\u{2014}".to_owned(), // "—"
        }
    }
}

#[must_use]
pub fn compute_storage_percentage(
    row_size_bytes: u64,
    parent_total_bytes: u64,
    row_known: bool,
) -> StoragePercentage {
    if !row_known || parent_total_bytes == 0 {
        return StoragePercentage::default();
    }
    let ratio = ((row_size_bytes as f64) / (parent_total_bytes as f64)).min(1.0);
    let display = format!("{:.1}%", ratio * 100.0);
    StoragePercentage {
        known: true,
        sort_key: ratio,
        display,
    }
}

#[must_use]
pub fn storage_percentage_nearly_equal(left: f64, right: f64) -> bool {
    const EPSILON: f64 = 1e-12;
    (left - right).abs() <= EPSILON
}
