//! Filesystem entry records, partial update masks, and folder aggregate results.

use bitflags::bitflags;

use crate::identity::FileId;

/// One filesystem entry's persisted fields -- `$STANDARD_INFORMATION` /
/// `$FILE_NAME` allowlisted metadata only (never `$DATA` content).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EntryRecord {
    pub id: FileId,
    pub parent_id: FileId,
    /// UTF-16 code units (preserving Windows filename representation).
    pub name: Vec<u16>,
    pub size_bytes: u64,
    /// On-disk allocated size. `allocated_size_known` is the explicit unknown
    /// state -- `0` is a valid known size, persisted as `0` vs SQLite `NULL`.
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub last_access_time: u64,
    pub attributes: u32,
}

bitflags! {
    /// Bitmask describing which fields in an [`EntryRecord`] delta are authoritative.
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
    pub struct EntryFieldMask: u32 {
        const PARENT_ID            = 1 << 0;
        const NAME                 = 1 << 1;
        const SIZE_BYTES           = 1 << 2;
        const CREATION_TIME        = 1 << 3;
        const LAST_MODIFIED_TIME   = 1 << 4;
        const LAST_ACCESS_TIME     = 1 << 5;
        const ATTRIBUTES           = 1 << 6;
        const ALLOCATED_SIZE_BYTES = 1 << 7;
        const ALL                  = 0xFF;
    }
}

impl Default for EntryFieldMask {
    #[inline]
    fn default() -> Self {
        Self::ALL
    }
}

impl EntryFieldMask {
    #[inline]
    pub const fn has(self, field: Self) -> bool {
        self.contains(field)
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum EntryChangeKind {
    #[default]
    Upsert,
    Remove,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EntryChange {
    pub kind: EntryChangeKind,
    /// For `Remove`, only `record.id` is required.
    pub record: EntryRecord,
    pub fields: EntryFieldMask,
}

impl EntryChange {
    #[inline]
    pub fn upsert(record: EntryRecord) -> Self {
        Self {
            kind: EntryChangeKind::Upsert,
            record,
            fields: EntryFieldMask::ALL,
        }
    }

    #[inline]
    pub fn upsert_partial(record: EntryRecord, fields: EntryFieldMask) -> Self {
        Self {
            kind: EntryChangeKind::Upsert,
            record,
            fields,
        }
    }

    #[inline]
    pub fn remove(id: FileId) -> Self {
        Self {
            kind: EntryChangeKind::Remove,
            record: EntryRecord {
                id,
                ..EntryRecord::default()
            },
            fields: EntryFieldMask::ALL,
        }
    }
}

/// Recursive subtree aggregate over a folder within a volume.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FolderAggregateResult {
    pub item_count: u64,
    pub total_size_bytes: u64,
    pub total_allocated_size_bytes: u64,
    pub allocated_bytes_known_count: u64,
    pub allocated_bytes_total_count: u64,
    pub complete: bool,
    pub truncated_or_overflowed: bool,
}

/// Traversal telemetry for recursive folder aggregate computation (G3).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FolderAggregateTraversalStats {
    pub sql_statements: usize,
    pub peak_visited_dirs: usize,
    pub peak_frontier_dirs: usize,
    pub cancelled: bool,
}

impl Default for FolderAggregateResult {
    #[inline]
    fn default() -> Self {
        Self {
            item_count: 0,
            total_size_bytes: 0,
            total_allocated_size_bytes: 0,
            allocated_bytes_known_count: 0,
            allocated_bytes_total_count: 0,
            complete: true,
            truncated_or_overflowed: false,
        }
    }
}
