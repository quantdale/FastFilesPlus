//! FNV-1a 64-bit UTF-16LE ordinal identity hashing (`UiaIdentity.h`).

const FNV_OFFSET_BASIS: u64 = 14_695_981_039_346_656_037;
const FNV_PRIME: u64 = 1_099_511_628_211;

#[must_use]
pub fn uia_hash_wide(text: &[u16]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &unit in text {
        hash ^= u64::from(unit & 0xFF);
        hash = hash.wrapping_mul(FNV_PRIME);
        hash ^= u64::from((unit >> 8) & 0xFF);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[must_use]
pub fn uia_hash_str(text: &str) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for unit in text.encode_utf16() {
        hash ^= u64::from(unit & 0xFF);
        hash = hash.wrapping_mul(FNV_PRIME);
        hash ^= u64::from((unit >> 8) & 0xFF);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[must_use]
pub const fn uia_hash_mix(mut hash: u64, value: u64) -> u64 {
    hash ^= value;
    hash.wrapping_mul(FNV_PRIME)
}

#[must_use]
pub const fn uia_hash_low(hash: u64) -> i32 {
    (hash & 0xFFFF_FFFF) as i32
}

#[must_use]
pub const fn uia_hash_high(hash: u64) -> i32 {
    ((hash >> 32) & 0xFFFF_FFFF) as i32
}

#[must_use]
pub fn uia_item_identity_hash(
    volume_row_id: i64,
    file_id_low: u64,
    file_id_high: u64,
    full_path: &str,
) -> u64 {
    if volume_row_id != 0 && (file_id_low != 0 || file_id_high != 0) {
        let mut hash = uia_hash_str("frn");
        hash = uia_hash_mix(hash, volume_row_id as u64);
        hash = uia_hash_mix(hash, file_id_low);
        hash = uia_hash_mix(hash, file_id_high);
        return hash;
    }
    uia_hash_str(full_path)
}

#[must_use]
pub fn uia_search_identity_hash(volume_id: i64, id: u64, folder: &str, name: &str) -> u64 {
    if volume_id != 0 && id != 0 {
        let mut hash = uia_hash_str("sid");
        hash = uia_hash_mix(hash, volume_id as u64);
        hash = uia_hash_mix(hash, id);
        return hash;
    }
    let hash = uia_hash_str(folder);
    uia_hash_mix(hash, uia_hash_str(name))
}
