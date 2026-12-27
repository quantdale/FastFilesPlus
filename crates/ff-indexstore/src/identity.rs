//! Durable and in-memory entry/volume identity types.

use std::hash::{Hash, Hasher};

/// A file's identity within its volume. Wide enough for both NTFS's 64-bit
/// FileReferenceNumber (`high == 0`) and ReFS's 128-bit file identifier.
/// Never compared or hashed across volumes without pairing with a
/// [`VolumeRowId`] -- see [`EntryKey`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct FileId {
    pub low: u64,
    pub high: u64,
}

impl FileId {
    #[inline]
    pub const fn new(low: u64, high: u64) -> Self {
        Self { low, high }
    }

    #[inline]
    pub const fn from_ntfs(frn: u64) -> Self {
        Self { low: frn, high: 0 }
    }
}

/// Durable, cross-restart volume identity: volume GUID plus cached serial number.
/// Distinct from the wire protocol's ephemeral, connection-scoped `VolumeId`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct VolumeKey {
    pub volume_guid: [u8; 16],
    pub serial_number: u32,
}

impl VolumeKey {
    #[inline]
    pub const fn new(volume_guid: [u8; 16], serial_number: u32) -> Self {
        Self {
            volume_guid,
            serial_number,
        }
    }
}

/// Dense, per-volume SQLite row id (`volumes.id`), never reused after `forget_volume`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct VolumeRowId(pub i64);

impl VolumeRowId {
    #[inline]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl From<i64> for VolumeRowId {
    #[inline]
    fn from(value: i64) -> Self {
        Self(value)
    }
}

impl From<VolumeRowId> for i64 {
    #[inline]
    fn from(value: VolumeRowId) -> Self {
        value.0
    }
}

/// Identifies one entry uniquely across the entire store: `(volume_row_id, frn)`.
/// Never a path string.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub struct EntryKey {
    pub volume_row_id: VolumeRowId,
    pub frn: FileId,
}

impl EntryKey {
    #[inline]
    pub const fn new(volume_row_id: VolumeRowId, frn: FileId) -> Self {
        Self { volume_row_id, frn }
    }

    /// Well-distributed 64-bit hash preserving low-bit entropy for power-of-2
    /// linear probing (`FlatHashMap` / `FlatChildrenMap` with 64-step bound).
    #[inline]
    pub const fn hash_u64(self) -> u64 {
        let mut h = self.volume_row_id.0 as u64;
        h ^= self
            .frn
            .low
            .wrapping_add(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(h << 6)
            .wrapping_add(h >> 2);
        h ^= self
            .frn
            .high
            .wrapping_add(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(h << 6)
            .wrapping_add(h >> 2);
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        h
    }
}

impl Hash for EntryKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash_u64());
    }
}

/// Dedicated zero-overhead hasher for `EntryKey` (and `u64`/`u32` keys) in
/// open-addressed power-of-2 tables.
#[derive(Copy, Clone, Debug, Default)]
pub struct EntryKeyHasher;

impl EntryKeyHasher {
    #[inline]
    pub const fn hash_entry_key(key: EntryKey) -> u64 {
        key.hash_u64()
    }
}
