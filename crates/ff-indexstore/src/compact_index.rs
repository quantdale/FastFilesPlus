//! UFFS-inspired compact flat search index with CSR trigram, extension, and children arrays,
//! plus DFS pre-order layout (`subtree_end`) for O(1) recursive subtree membership and contiguous
//! folder-scoped scans.
//!
//! Designed for sub-5ms interactive search across 1M+ entries with zero mutex contention
//! (readers hold an immutable `Arc<CompactSearchIndex>`) and fast binary cold-start loading
//! via [`crate::compact_cache`].

use std::collections::HashMap;

use crate::flat_hash_map::FlatHashMap;
use crate::fold_classification::name_requires_candidate_side_set;
use crate::identity::{EntryKey, FileId, VolumeKey, VolumeRowId};
use crate::projection::Projection;
use crate::store::Store;

/// Bit flags packed into [`CompactRecord::flags`].
pub const K_COMPACT_FLAG_IS_DIR: u16 = 1 << 0;
pub const K_COMPACT_FLAG_ALLOC_KNOWN: u16 = 1 << 1;
pub const K_COMPACT_FLAG_NAME_ASCII: u16 = 1 << 2;
pub const K_COMPACT_FLAG_IS_VOLUME_ROOT: u16 = 1 << 3;
pub const K_COMPACT_FLAG_EXCEPTIONAL_FOLD: u16 = 1 << 4;

const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_MAX_PATH_DEPTH: usize = 512;

/// Number of printable non-uppercase ASCII bytes (`0x20..=0x7E` minus `'A'..='Z'`).
const DENSE_RADIX: usize = 69;
const DENSE_RADIX_SQ: usize = DENSE_RADIX * DENSE_RADIX;
const DENSE_SIZE: usize = DENSE_RADIX * DENSE_RADIX * DENSE_RADIX; // 328,509 (~1.31 MiB as u32)
const DENSE_INVALID: u8 = 0xFF;

const ASCII_TO_DENSE: [u8; 128] = {
    let mut table = [DENSE_INVALID; 128];
    let mut code = 0u8;
    let mut b = 0x20usize;
    while b <= 0x7E {
        if !(b >= b'A' as usize && b <= b'Z' as usize) {
            table[b] = code;
            code += 1;
        }
        b += 1;
    }
    table
};

const DENSE_TO_ASCII: [u8; DENSE_RADIX] = {
    let mut table = [0u8; DENSE_RADIX];
    let mut code = 0usize;
    let mut b = 0x20usize;
    while b <= 0x7E {
        if !(b >= b'A' as usize && b <= b'Z' as usize) {
            table[code] = b as u8;
            code += 1;
        }
        b += 1;
    }
    table
};

const CHAR_MASK_LUT: [u64; 128] = {
    let mut table = [0u64; 128];
    let mut b = 0usize;
    while b < 128 {
        let bit = ascii_char_mask_bit(b as u8);
        if bit < 63 {
            table[b] = 1u64 << bit;
        }
        b += 1;
    }
    table
};

/// Metadata for one indexed volume inside [`CompactSearchIndex`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactVolumeInfo {
    pub row_id: VolumeRowId,
    pub key: VolumeKey,
    /// Drive prefix without trailing backslash (e.g. `"C:"`, `"D:"`).
    pub prefix: String,
    /// Index of this volume's root directory record inside `records` (`u32::MAX` if absent).
    pub root_idx: u32,
    pub available: bool,
}

/// Compact flat search row (`72` bytes, zero padding) storing direct array indices (`parent_idx`),
/// offsets into contiguous UTF-8 name arenas, interned extension ID, and 64-bit char bitmask.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactRecord {
    pub volume_idx: u16,
    pub ext_id: u16,
    pub name_len: u16,
    pub flags: u16,
    pub name_offset: u32,
    pub parent_idx: u32,
    pub frn_low: u64,
    pub frn_high: u64,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub modified_time: u64,
    pub created_time: u64,
    pub char_mask: u64,
}

const _: () = assert!(std::mem::size_of::<CompactRecord>() == 72);

impl CompactRecord {
    #[inline]
    pub const fn is_dir(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_IS_DIR) != 0
    }

    #[inline]
    pub const fn allocated_known(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_ALLOC_KNOWN) != 0
    }

    #[inline]
    pub const fn name_is_ascii(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_NAME_ASCII) != 0
    }

    #[inline]
    pub const fn is_volume_root(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_IS_VOLUME_ROOT) != 0
    }

    #[inline]
    pub const fn is_exceptional_fold(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_EXCEPTIONAL_FOLD) != 0
    }
}

/// Outcome of querying [`CsrTrigramIndex`] for literal search terms.
#[derive(Debug, PartialEq, Eq)]
pub enum TrigramLookup {
    /// No selective trigram could be used (e.g. all terms < 3 chars, or all trigrams pruned,
    /// or candidate count exceeded `max_candidates`). Caller should run parallel full/masked scan.
    FullScan,
    /// Authoritative sorted candidate record indices (may be empty if a required trigram is absent).
    Candidates(Vec<u32>),
}

/// Borrowed or owned trigram lookup result to avoid cloning large single-posting slices.
#[derive(Debug, PartialEq, Eq)]
pub enum TrigramLookupRef<'a> {
    FullScan,
    Borrowed(&'a [u32]),
    Owned(Vec<u32>),
}

/// Compressed Sparse Row (CSR) character-trigram inverted index (UFFS layout).
///
/// Keys are sorted `u64` packed ASCII-folded 3-byte ASCII trigrams (or 3 UTF-16 code units).
/// Zero per-posting heap allocations; cache-friendly contiguous arrays; bulk-serializable.
#[derive(Clone, Debug, Default)]
pub struct CsrTrigramIndex {
    pub keys: Vec<u64>,
    pub offsets: Vec<u32>,
    pub values: Vec<u32>,
    /// Sorted trigram keys pruned for exceeding the high-frequency cap (> 25% of records).
    /// Queries skip pruned trigrams instead of treating them as absent.
    pub pruned_keys: Vec<u64>,
    /// Sorted record indices whose names require the host fold-exceptional side-set.
    pub exceptional: Vec<u32>,
}

/// Stack-allocated small set for deduplicating `u32` dense trigrams inside one filename.
struct TinyDenseSet {
    stack: [u32; 32],
    stack_len: usize,
    overflow: Vec<u32>,
}

impl TinyDenseSet {
    #[inline]
    fn new() -> Self {
        Self {
            stack: [0; 32],
            stack_len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.stack_len = 0;
        self.overflow.clear();
    }

    #[inline]
    fn insert(&mut self, key: u32) -> bool {
        for &existing in &self.stack[..self.stack_len] {
            if existing == key {
                return false;
            }
        }
        if self.stack_len < self.stack.len() {
            self.stack[self.stack_len] = key;
            self.stack_len += 1;
            return true;
        }
        if self.overflow.contains(&key) {
            return false;
        }
        self.overflow.push(key);
        true
    }
}

/// Stack-allocated small set for deduplicating `u64` trigrams inside one filename.
struct TinyTriSet {
    stack: [u64; 32],
    stack_len: usize,
    overflow: Vec<u64>,
}

impl TinyTriSet {
    #[inline]
    fn new() -> Self {
        Self {
            stack: [0; 32],
            stack_len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.stack_len = 0;
        self.overflow.clear();
    }

    #[inline]
    fn insert(&mut self, key: u64) -> bool {
        for &existing in &self.stack[..self.stack_len] {
            if existing == key {
                return false;
            }
        }
        if self.stack_len < self.stack.len() {
            self.stack[self.stack_len] = key;
            self.stack_len += 1;
            return true;
        }
        if self.overflow.contains(&key) {
            return false;
        }
        self.overflow.push(key);
        true
    }
}

#[inline]
const fn pack_trigram_u16(c0: u16, c1: u16, c2: u16) -> u64 {
    (c0 as u64) | ((c1 as u64) << 16) | ((c2 as u64) << 32)
}

#[inline]
fn extract_record_trigrams(
    rec: &CompactRecord,
    names_folded: &[u8],
    seen: &mut TinyTriSet,
    u16_scratch: &mut Vec<u16>,
    mut emit: impl FnMut(u64),
) {
    let start = rec.name_offset as usize;
    let end = start.saturating_add(rec.name_len as usize);
    let Some(bytes) = names_folded.get(start..end) else {
        return;
    };
    seen.clear();
    if rec.name_is_ascii() {
        if bytes.len() < 3 {
            return;
        }
        for w in bytes.windows(3) {
            let tri = pack_trigram_u16(u16::from(w[0]), u16::from(w[1]), u16::from(w[2]));
            if seen.insert(tri) {
                emit(tri);
            }
        }
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        u16_scratch.clear();
        u16_scratch.extend(s.encode_utf16());
        if u16_scratch.len() < 3 {
            return;
        }
        for w in u16_scratch.windows(3) {
            let tri = pack_trigram_u16(w[0], w[1], w[2]);
            if seen.insert(tri) {
                emit(tri);
            }
        }
    }
}

#[derive(Copy, Clone)]
enum ClassifiedTri {
    Dense(u32),
    Rare(u64),
}

#[inline]
fn extract_record_trigrams_classified(
    rec: &CompactRecord,
    names_folded: &[u8],
    seen_dense: &mut TinyDenseSet,
    seen_rare: &mut TinyTriSet,
    u16_scratch: &mut Vec<u16>,
    mut emit: impl FnMut(ClassifiedTri),
) {
    let start = rec.name_offset as usize;
    let end = start.saturating_add(rec.name_len as usize);
    let Some(bytes) = names_folded.get(start..end) else {
        return;
    };
    seen_dense.clear();
    seen_rare.clear();
    if rec.name_is_ascii() {
        if bytes.len() < 3 {
            return;
        }
        for w in bytes.windows(3) {
            let b0 = w[0];
            let b1 = w[1];
            let b2 = w[2];
            if (b0 | b1 | b2) < 128 {
                let d0 = ASCII_TO_DENSE[b0 as usize];
                let d1 = ASCII_TO_DENSE[b1 as usize];
                let d2 = ASCII_TO_DENSE[b2 as usize];
                if (d0 | d1 | d2) < 128 {
                    // Encode with `d2` most significant so `dense_id` order matches
                    // `pack_trigram_u16(c0, c1, c2)` sorted order with zero sorting!
                    let dense_id = (u32::from(d2) * (DENSE_RADIX as u32) + u32::from(d1))
                        * (DENSE_RADIX as u32)
                        + u32::from(d0);
                    if seen_dense.insert(dense_id) {
                        emit(ClassifiedTri::Dense(dense_id));
                    }
                    continue;
                }
            }
            let tri = pack_trigram_u16(u16::from(b0), u16::from(b1), u16::from(b2));
            if seen_rare.insert(tri) {
                emit(ClassifiedTri::Rare(tri));
            }
        }
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        u16_scratch.clear();
        u16_scratch.extend(s.encode_utf16());
        if u16_scratch.len() < 3 {
            return;
        }
        for w in u16_scratch.windows(3) {
            let u0 = w[0];
            let u1 = w[1];
            let u2 = w[2];
            if (u0 | u1 | u2) < 128 {
                let d0 = ASCII_TO_DENSE[u0 as usize];
                let d1 = ASCII_TO_DENSE[u1 as usize];
                let d2 = ASCII_TO_DENSE[u2 as usize];
                if (d0 | d1 | d2) < 128 {
                    // Encode with `d2` most significant so `dense_id` order matches
                    // `pack_trigram_u16(c0, c1, c2)` sorted order with zero sorting!
                    let dense_id = (u32::from(d2) * (DENSE_RADIX as u32) + u32::from(d1))
                        * (DENSE_RADIX as u32)
                        + u32::from(d0);
                    if seen_dense.insert(dense_id) {
                        emit(ClassifiedTri::Dense(dense_id));
                    }
                    continue;
                }
            }
            let tri = pack_trigram_u16(u0, u1, u2);
            if seen_rare.insert(tri) {
                emit(ClassifiedTri::Rare(tri));
            }
        }
    }
}

/// Wrapper allowing scoped worker threads to write to strictly disjoint slices of `values`.
#[derive(Copy, Clone)]
struct SyncMutU32Ptr(*mut u32);
// SAFETY: `SyncMutU32Ptr` is used strictly inside `CsrTrigramIndex::build` Pass 2 where each
// scoped worker writes only to its disjoint `[chunk_offset..chunk_offset + chunk_count)` subranges
// computed from exact Pass-1 per-chunk counts.
unsafe impl Send for SyncMutU32Ptr {}
// SAFETY: Disjoint element writes across scoped worker threads never alias.
unsafe impl Sync for SyncMutU32Ptr {}

impl CsrTrigramIndex {
    /// Builds a CSR trigram index via parallel Pass-1 counting (direct flat ASCII trigram table +
    /// `FlatHashMap` rare fallback) + per-chunk prefix sum + lock-free parallel Pass-2 scatter so
    /// every posting list is strictly sorted with zero per-list sorts and zero SipHash lookups.
    pub fn build(records: &[CompactRecord], names_folded: &[u8]) -> Self {
        if records.is_empty() {
            return Self {
                keys: Vec::new(),
                offsets: vec![0],
                values: Vec::new(),
                pruned_keys: Vec::new(),
                exceptional: Vec::new(),
            };
        }

        // Fast small-index path avoids allocating dense 1.31 MiB tables for tiny datasets.
        if records.len() < 8192 {
            return Self::build_small(records, names_folded);
        }

        let max_threads = if records.len() >= 250_000 { 2 } else { 4 };
        let threads = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(2)
            .clamp(1, max_threads);
        let chunk_size = records.len().div_ceil(threads).max(4096);
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(threads);
        let mut off = 0usize;
        while off < records.len() {
            let end = (off + chunk_size).min(records.len());
            ranges.push((off, end));
            off = end;
        }
        let num_chunks = ranges.len();

        // Pass 1: count unique trigrams per chunk into flat dense ASCII arrays + rare FlatHashMap.
        type Pass1ChunkResult = (Vec<u32>, FlatHashMap<u64, u32>, Vec<u32>);
        let chunk_results: Vec<Pass1ChunkResult> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(num_chunks);
            for &(start, end) in &ranges {
                let slice = &records[start..end];
                let base_idx = start as u32;
                handles.push(scope.spawn(move || {
                    let mut dense_counts = vec![0u32; DENSE_SIZE];
                    let mut rare_counts: FlatHashMap<u64, u32> = FlatHashMap::new();
                    let mut exc: Vec<u32> = Vec::new();
                    let mut seen_dense = TinyDenseSet::new();
                    let mut seen_rare = TinyTriSet::new();
                    let mut u16_scratch = Vec::with_capacity(64);
                    for (local_i, rec) in slice.iter().enumerate() {
                        let rec_idx = base_idx + local_i as u32;
                        if rec.is_exceptional_fold() {
                            exc.push(rec_idx);
                        }
                        if rec.is_volume_root() {
                            continue;
                        }
                        extract_record_trigrams_classified(
                            rec,
                            names_folded,
                            &mut seen_dense,
                            &mut seen_rare,
                            &mut u16_scratch,
                            |ct| match ct {
                                ClassifiedTri::Dense(dense_id) => {
                                    dense_counts[dense_id as usize] += 1;
                                }
                                ClassifiedTri::Rare(tri) => {
                                    *rare_counts.get_or_insert_default(tri) += 1;
                                }
                            },
                        );
                    }
                    (dense_counts, rare_counts, exc)
                }));
            }
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| (Vec::new(), FlatHashMap::new(), Vec::new()))
                })
                .collect()
        });

        let mut chunk_dense_counts: Vec<Vec<u32>> = Vec::with_capacity(num_chunks);
        let mut chunk_rare_counts: Vec<FlatHashMap<u64, u32>> = Vec::with_capacity(num_chunks);
        let mut exceptional: Vec<u32> = Vec::new();
        for (dense, rare, exc) in chunk_results {
            chunk_dense_counts.push(dense);
            chunk_rare_counts.push(rare);
            exceptional.extend(exc);
        }

        // Prune high-frequency trigrams (> 25% of records, floor 4096) and collect active keys.
        // Because `dense_id = (d2 * 69 + d1) * 69 + d0` and `DENSE_TO_ASCII` is strictly increasing,
        // `dense_active` is ALREADY strictly sorted by `pack_trigram_u16`!
        let freq_cap = (records.len() / 4).max(4096);
        let mut pruned_keys: Vec<u64> = Vec::new();
        let mut dense_active: Vec<(u64, u32)> = Vec::with_capacity(65_536);

        for dense_id in 0..DENSE_SIZE {
            let mut sum = 0u32;
            for c in &chunk_dense_counts {
                sum = sum.saturating_add(c[dense_id]);
            }
            if sum == 0 {
                continue;
            }
            let d2 = dense_id / DENSE_RADIX_SQ;
            let rem = dense_id - d2 * DENSE_RADIX_SQ;
            let d1 = rem / DENSE_RADIX;
            let d0 = rem - d1 * DENSE_RADIX;
            let tri = pack_trigram_u16(
                u16::from(DENSE_TO_ASCII[d0]),
                u16::from(DENSE_TO_ASCII[d1]),
                u16::from(DENSE_TO_ASCII[d2]),
            );
            if (sum as usize) > freq_cap {
                pruned_keys.push(tri);
            } else {
                dense_active.push((tri, dense_id as u32));
            }
        }

        let mut global_rare: FlatHashMap<u64, u32> = FlatHashMap::new();
        for rare in &chunk_rare_counts {
            rare.for_each(|&tri, &cnt| {
                *global_rare.get_or_insert_default(tri) += cnt;
            });
        }
        let mut rare_active: Vec<u64> = Vec::with_capacity(global_rare.len());
        global_rare.for_each(|&tri, &cnt| {
            if (cnt as usize) > freq_cap {
                pruned_keys.push(tri);
            } else {
                rare_active.push(tri);
            }
        });
        drop(global_rare);

        pruned_keys.sort_unstable();
        rare_active.sort_unstable();

        // Merge already-sorted `dense_active` and `rare_active` in O(D + R) preserving sequential
        // access to `chunk_dense_counts`!
        let key_count = dense_active.len() + rare_active.len();
        let mut keys = Vec::with_capacity(key_count);
        let mut offsets = Vec::with_capacity(key_count + 1);
        let mut dense_to_ki = vec![u32::MAX; DENSE_SIZE];
        let mut rare_to_ki: FlatHashMap<u64, u32> = FlatHashMap::new();
        if !rare_active.is_empty() {
            rare_to_ki.reserve(rare_active.len());
        }
        let mut chunk_write_pos: Vec<Vec<u32>> =
            (0..num_chunks).map(|_| vec![0u32; key_count]).collect();

        let mut running = 0u32;
        let mut di = 0usize;
        let mut ri = 0usize;
        while di < dense_active.len() || ri < rare_active.len() {
            let take_dense = match (dense_active.get(di), rare_active.get(ri)) {
                (Some(&(dt, _)), Some(&rt)) => dt <= rt,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            let ki = keys.len();
            if take_dense {
                let (tri, dense_id) = dense_active[di];
                di += 1;
                keys.push(tri);
                offsets.push(running);
                let d = dense_id as usize;
                dense_to_ki[d] = ki as u32;
                for t in 0..num_chunks {
                    chunk_write_pos[t][ki] = running;
                    running = running.saturating_add(chunk_dense_counts[t][d]);
                }
            } else {
                let tri = rare_active[ri];
                ri += 1;
                keys.push(tri);
                offsets.push(running);
                rare_to_ki.insert(tri, ki as u32);
                for t in 0..num_chunks {
                    chunk_write_pos[t][ki] = running;
                    let cnt = chunk_rare_counts[t].get(&tri).copied().unwrap_or(0);
                    running = running.saturating_add(cnt);
                }
            }
        }
        offsets.push(running);

        // Free Pass-1 count tables before allocating the CSR values array.
        drop(chunk_dense_counts);
        drop(chunk_rare_counts);
        drop(dense_active);
        drop(rare_active);

        // Pass 2: parallel lock-free scatter into strictly disjoint ranges of `values`.
        let mut values = vec![0u32; running as usize];
        let values_ptr = SyncMutU32Ptr(values.as_mut_ptr());
        let values_len = values.len();
        let dense_lut: &[u32] = &dense_to_ki;
        let rare_lut: &FlatHashMap<u64, u32> = &rare_to_ki;

        std::thread::scope(|scope| {
            for (t, mut write_pos) in chunk_write_pos.into_iter().enumerate() {
                let (start, end) = ranges[t];
                let slice = &records[start..end];
                let base_idx = start as u32;
                scope.spawn(move || {
                    let mut seen_dense = TinyDenseSet::new();
                    let mut seen_rare = TinyTriSet::new();
                    let mut u16_scratch = Vec::with_capacity(64);
                    let raw_ptr = values_ptr;
                    for (local_i, rec) in slice.iter().enumerate() {
                        if rec.is_volume_root() {
                            continue;
                        }
                        let rec_idx = base_idx + local_i as u32;
                        extract_record_trigrams_classified(
                            rec,
                            names_folded,
                            &mut seen_dense,
                            &mut seen_rare,
                            &mut u16_scratch,
                            |ct| {
                                let ki = match ct {
                                    ClassifiedTri::Dense(dense_id) => dense_lut[dense_id as usize],
                                    ClassifiedTri::Rare(tri) => {
                                        rare_lut.get(&tri).copied().unwrap_or(u32::MAX)
                                    }
                                };
                                if ki != u32::MAX {
                                    let wp = &mut write_pos[ki as usize];
                                    let pos = *wp as usize;
                                    if pos < values_len {
                                        // SAFETY: `pos` falls within this worker's exact disjoint
                                        // subrange `[chunk_write_pos[t][ki], chunk_write_pos[t][ki] + count[t][ki])`
                                        // bounded by `values_len`.
                                        unsafe {
                                            *raw_ptr.0.add(pos) = rec_idx;
                                        }
                                        *wp += 1;
                                    }
                                }
                            },
                        );
                    }
                });
            }
        });

        Self {
            keys,
            offsets,
            values,
            pruned_keys,
            exceptional,
        }
    }

    fn build_small(records: &[CompactRecord], names_folded: &[u8]) -> Self {
        let mut counts: FlatHashMap<u64, u32> = FlatHashMap::new();
        counts.reserve(records.len().min(4096));
        let mut exceptional: Vec<u32> = Vec::new();
        let mut seen = TinyTriSet::new();
        let mut u16_scratch = Vec::with_capacity(64);
        for (rec_i, rec) in records.iter().enumerate() {
            let rec_idx = rec_i as u32;
            if rec.is_exceptional_fold() {
                exceptional.push(rec_idx);
            }
            if rec.is_volume_root() {
                continue;
            }
            extract_record_trigrams(rec, names_folded, &mut seen, &mut u16_scratch, |tri| {
                *counts.get_or_insert_default(tri) += 1;
            });
        }

        let freq_cap = (records.len() / 4).max(4096);
        let mut pruned_keys: Vec<u64> = Vec::new();
        let mut sorted_keys: Vec<(u64, u32)> = Vec::with_capacity(counts.len());
        counts.for_each(|&tri, &cnt| {
            if (cnt as usize) > freq_cap {
                pruned_keys.push(tri);
            } else {
                sorted_keys.push((tri, cnt));
            }
        });
        pruned_keys.sort_unstable();
        sorted_keys.sort_unstable_by_key(|&(tri, _)| tri);

        let key_count = sorted_keys.len();
        let mut keys = Vec::with_capacity(key_count);
        let mut offsets = Vec::with_capacity(key_count + 1);
        let mut lut: FlatHashMap<u64, u32> = FlatHashMap::new();
        lut.reserve(key_count);
        let mut running = 0u32;
        for (ki, &(tri, cnt)) in sorted_keys.iter().enumerate() {
            keys.push(tri);
            offsets.push(running);
            lut.insert(tri, ki as u32);
            running = running.saturating_add(cnt);
        }
        offsets.push(running);

        let mut write_pos = offsets[..key_count].to_vec();
        let mut values = vec![0u32; running as usize];
        for (rec_i, rec) in records.iter().enumerate() {
            if rec.is_volume_root() {
                continue;
            }
            let rec_idx = rec_i as u32;
            extract_record_trigrams(rec, names_folded, &mut seen, &mut u16_scratch, |tri| {
                if let Some(&ki) = lut.get(&tri) {
                    let wp = &mut write_pos[ki as usize];
                    let pos = *wp as usize;
                    if pos < values.len() {
                        values[pos] = rec_idx;
                        *wp += 1;
                    }
                }
            });
        }

        Self {
            keys,
            offsets,
            values,
            pruned_keys,
            exceptional,
        }
    }

    #[inline]
    pub fn get_posting(&self, packed: u64) -> Option<&[u32]> {
        let idx = self.keys.binary_search(&packed).ok()?;
        let start = *self.offsets.get(idx)? as usize;
        let end = *self.offsets.get(idx + 1)? as usize;
        self.values.get(start..end)
    }

    #[inline]
    pub fn is_pruned(&self, packed: u64) -> bool {
        self.pruned_keys.binary_search(&packed).is_ok()
    }

    /// Borrow-friendly variant of [`Self::lookup_terms`] that avoids cloning a single posting
    /// slice when `exceptional` is empty.
    pub fn lookup_terms_ref<'a>(
        &'a self,
        folded_ascii_terms: &[&[u16]],
        max_candidates: usize,
    ) -> TrigramLookupRef<'a> {
        let mut query_trigrams: Vec<u64> = Vec::new();
        for &term in folded_ascii_terms {
            if term.len() < 3 || !term.iter().all(|&c| c <= 0x7f) {
                continue;
            }
            // Emit non-overlapping strided trigrams (`0, 3, ...`) plus the trailing trigram
            // (`len - 3`) so every byte of `term` is covered while avoiding redundant highly-
            // correlated adjacent-trigram intersections (e.g. `"fil"` ∩ `"ile"` before `"le_"`).
            let mut pos = 0usize;
            while pos + 3 <= term.len() {
                query_trigrams.push(pack_trigram_u16(term[pos], term[pos + 1], term[pos + 2]));
                pos += 3;
            }
            let last = term.len() - 3;
            if last % 3 != 0 {
                query_trigrams.push(pack_trigram_u16(term[last], term[last + 1], term[last + 2]));
            }
        }
        if query_trigrams.is_empty() {
            return TrigramLookupRef::FullScan;
        }
        query_trigrams.sort_unstable();
        query_trigrams.dedup();

        let mut postings: Vec<&[u32]> = Vec::with_capacity(query_trigrams.len());
        let mut any_missing = false;
        for tri in query_trigrams {
            if let Some(p) = self.get_posting(tri) {
                postings.push(p);
            } else if !self.is_pruned(tri) {
                any_missing = true;
                break;
            }
        }

        if any_missing {
            if self.exceptional.is_empty() {
                return TrigramLookupRef::Borrowed(&[]);
            }
            if max_candidates != 0 && self.exceptional.len() > max_candidates {
                return TrigramLookupRef::FullScan;
            }
            return TrigramLookupRef::Borrowed(&self.exceptional);
        }

        if postings.is_empty() {
            return TrigramLookupRef::FullScan;
        }

        postings.sort_unstable_by_key(|p| p.len());
        if postings.len() == 1 {
            let p0 = postings[0];
            if max_candidates != 0 && p0.len() > max_candidates {
                return TrigramLookupRef::FullScan;
            }
            if self.exceptional.is_empty() {
                return TrigramLookupRef::Borrowed(p0);
            }
            let mut merged = Vec::with_capacity(p0.len().saturating_add(self.exceptional.len()));
            union_sorted(&mut merged, p0, &self.exceptional);
            if max_candidates != 0 && merged.len() > max_candidates {
                return TrigramLookupRef::FullScan;
            }
            return TrigramLookupRef::Owned(merged);
        }

        let mut out = Vec::with_capacity(postings[0].len().min(4096));
        intersect_sorted_gallop(&mut out, postings[0], postings[1]);
        let mut scratch = Vec::new();
        for &posting in &postings[2..] {
            if out.is_empty() {
                break;
            }
            scratch.clear();
            intersect_sorted_gallop(&mut scratch, &out, posting);
            std::mem::swap(&mut out, &mut scratch);
        }
        if max_candidates != 0 && out.len() > max_candidates {
            return TrigramLookupRef::FullScan;
        }
        if !self.exceptional.is_empty() {
            let mut merged = Vec::with_capacity(out.len().saturating_add(self.exceptional.len()));
            union_sorted(&mut merged, &out, &self.exceptional);
            if max_candidates != 0 && merged.len() > max_candidates {
                return TrigramLookupRef::FullScan;
            }
            return TrigramLookupRef::Owned(merged);
        }
        TrigramLookupRef::Owned(out)
    }

    /// Intersects posting lists for all ASCII literal terms (len >= 3).
    /// Returns [`TrigramLookup::Candidates`] (including empty if any non-pruned trigram is absent),
    /// or [`TrigramLookup::FullScan`] if no usable trigram exists or candidates exceed `max_candidates`.
    pub fn lookup_terms(
        &self,
        folded_ascii_terms: &[&[u16]],
        max_candidates: usize,
    ) -> TrigramLookup {
        match self.lookup_terms_ref(folded_ascii_terms, max_candidates) {
            TrigramLookupRef::FullScan => TrigramLookup::FullScan,
            TrigramLookupRef::Borrowed(s) => TrigramLookup::Candidates(s.to_vec()),
            TrigramLookupRef::Owned(v) => TrigramLookup::Candidates(v),
        }
    }
}

/// Borrowed or owned extension posting lookup result.
#[derive(Debug, PartialEq, Eq)]
pub enum ExtLookupRef<'a> {
    Borrowed(&'a [u32]),
    Owned(Vec<u32>),
}

/// Compressed Sparse Row (CSR) lowercase-ASCII extension inverted index (`ext_id -> &[u32]`).
#[derive(Clone, Debug, Default)]
pub struct CsrExtensionIndex {
    /// Sorted unique lowercase extensions; index `i` corresponds to `ext_id = (i + 1) as u16`.
    pub ext_names: Vec<String>,
    /// CSR offsets (`len = ext_names.len() + 1`).
    pub offsets: Vec<u32>,
    /// Sorted record indices grouped by `ext_id`.
    pub values: Vec<u32>,
}

impl CsrExtensionIndex {
    #[inline]
    pub fn ext_id_of(&self, ext_lower: &str) -> Option<u16> {
        let idx = self
            .ext_names
            .binary_search_by(|s| s.as_str().cmp(ext_lower))
            .ok()?;
        u16::try_from(idx + 1).ok()
    }

    #[inline]
    pub fn posting_for_ext(&self, ext_lower: &str) -> Option<&[u32]> {
        let idx = self
            .ext_names
            .binary_search_by(|s| s.as_str().cmp(ext_lower))
            .ok()?;
        let start = *self.offsets.get(idx)? as usize;
        let end = *self.offsets.get(idx + 1)? as usize;
        self.values.get(start..end)
    }

    /// Borrow-friendly extension posting lookup that returns `&[u32]` without copying when a
    /// single extension matches.
    pub fn lookup_extensions_ref<'a>(
        &'a self,
        exts_lower: &[&str],
        max_candidates: usize,
    ) -> Option<ExtLookupRef<'a>> {
        if exts_lower.is_empty() {
            return None;
        }
        let mut lists: Vec<&'a [u32]> = Vec::with_capacity(exts_lower.len());
        let mut total_len = 0usize;
        for ext in exts_lower {
            if let Some(slice) = self.posting_for_ext(ext)
                && !slice.is_empty()
            {
                total_len = total_len.saturating_add(slice.len());
                if max_candidates != 0 && total_len > max_candidates {
                    return None;
                }
                lists.push(slice);
            }
        }
        if lists.is_empty() {
            return Some(ExtLookupRef::Borrowed(&[]));
        }
        if lists.len() == 1 {
            return Some(ExtLookupRef::Borrowed(lists[0]));
        }
        let mut merged = Vec::with_capacity(total_len);
        for slice in lists {
            merged.extend_from_slice(slice);
        }
        merged.sort_unstable();
        merged.dedup();
        Some(ExtLookupRef::Owned(merged))
    }

    /// Returns sorted union of record indices across all matching lowercase extensions.
    pub fn lookup_extensions(
        &self,
        exts_lower: &[&str],
        max_candidates: usize,
    ) -> Option<Vec<u32>> {
        self.lookup_extensions_ref(exts_lower, max_candidates)
            .map(|r| match r {
                ExtLookupRef::Borrowed(s) => s.to_vec(),
                ExtLookupRef::Owned(v) => v,
            })
    }
}

/// Complete immutable UFFS-style compact search index kept in RAM behind `Arc<CompactSearchIndex>`.
#[derive(Clone, Debug, Default)]
pub struct CompactSearchIndex {
    /// Database file size (`fastfiles.db`) when this snapshot was constructed (0 for in-memory).
    pub source_db_size: u64,
    /// Database file last-write timestamp (Windows FILETIME 100ns ticks) when constructed (0 if unset).
    pub source_db_mtime_100ns: u64,
    /// Packed SQLite page-1 `(file_change_counter << 32) | db_size_pages` when constructed (0 if unset).
    pub source_db_change_counter: u64,
    /// Deterministic SQLite digest of entry count + `entry_name_index_map` watermark + volume metadata.
    pub source_entries_digest: u64,
    /// `query_visible_epoch` of `IndexPipeline` when built (0 when loaded from cold binary cache).
    pub built_epoch: u64,
    pub volumes: Vec<CompactVolumeInfo>,
    /// Records stored in DFS pre-order per volume so every directory's recursive subtree occupies
    /// the contiguous slice `&records[dir + 1 .. subtree_end[dir]]`.
    pub records: Vec<CompactRecord>,
    /// Contiguous UTF-8 original-case filename arena.
    pub names_utf8: Vec<u8>,
    /// Contiguous UTF-8 ASCII-folded filename arena (1:1 byte offsets with `names_utf8`).
    pub names_folded: Vec<u8>,
    /// Exclusive DFS pre-order subtree end index (`len == records.len()`).
    /// Record `rec_idx` is a recursive descendant of `dir_idx` iff
    /// `rec_idx > dir_idx && rec_idx < subtree_end[dir_idx]`.
    pub subtree_end: Vec<u32>,
    /// CSR children index (`len(child_offsets) == records.len() + 1`).
    pub child_offsets: Vec<u32>,
    pub child_values: Vec<u32>,
    pub trigrams: CsrTrigramIndex,
    pub extensions: CsrExtensionIndex,
}

impl CompactSearchIndex {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    #[inline]
    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    #[inline]
    pub fn name_utf8_at(&self, rec: &CompactRecord) -> &str {
        let start = rec.name_offset as usize;
        let end = start.saturating_add(rec.name_len as usize);
        self.names_utf8
            .get(start..end)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }

    #[inline]
    pub fn name_folded_bytes_at(&self, rec: &CompactRecord) -> &[u8] {
        let start = rec.name_offset as usize;
        let end = start.saturating_add(rec.name_len as usize);
        self.names_folded.get(start..end).unwrap_or(&[])
    }

    #[inline]
    pub fn children_of(&self, dir_idx: u32) -> &[u32] {
        let i = dir_idx as usize;
        if i + 1 >= self.child_offsets.len() {
            return &[];
        }
        let s = self.child_offsets[i] as usize;
        let e = self.child_offsets[i + 1] as usize;
        self.child_values.get(s..e).unwrap_or(&[])
    }

    /// Returns the contiguous half-open DFS pre-order range `(start, end)` of all recursive
    /// descendants of `dir_idx` (excluding `dir_idx` itself).
    #[inline]
    pub fn subtree_range(&self, dir_idx: u32) -> Option<(usize, usize)> {
        let end = *self.subtree_end.get(dir_idx as usize)? as usize;
        let start = (dir_idx as usize).saturating_add(1);
        if start <= end && end <= self.records.len() {
            Some((start, end))
        } else {
            None
        }
    }

    /// Resolves a normalized Windows directory path (e.g. `D:\Documents\tryPython\FastFiles-rs`
    /// or `C:\`) to its `record_idx` in `O(depth * avg_dir_children)`.
    pub fn find_dir_index_by_path(&self, path: &str) -> Option<u32> {
        let trimmed = path.trim().trim_end_matches(['\\', '/']);
        if trimmed.len() < 2 || trimmed.as_bytes()[1] != b':' {
            return None;
        }
        let drive_prefix = &trimmed[..2];
        let vol = self
            .volumes
            .iter()
            .find(|v| v.available && v.prefix.eq_ignore_ascii_case(drive_prefix))?;
        if vol.root_idx == u32::MAX || (vol.root_idx as usize) >= self.records.len() {
            return None;
        }
        let mut cur = vol.root_idx;
        let rest = trimmed[2..].trim_start_matches(['\\', '/']);
        if rest.is_empty() {
            return Some(cur);
        }
        for segment in rest.split(['\\', '/']).filter(|s| !s.is_empty()) {
            let seg_folded = fold_ascii_str(segment);
            let mut found = None;
            for &child_idx in self.children_of(cur) {
                let rec = &self.records[child_idx as usize];
                if !rec.is_dir() {
                    continue;
                }
                if self.name_folded_bytes_at(rec) == seg_folded.as_bytes() {
                    found = Some(child_idx);
                    break;
                }
            }
            cur = found?;
        }
        Some(cur)
    }

    /// Returns `true` iff `rec_idx` is a direct child (when `!recursive`) or descendant
    /// (when `recursive`) of `scope_dir_idx` in O(1) via DFS `subtree_end`.
    #[inline]
    pub fn is_in_subtree(&self, rec_idx: u32, scope_dir_idx: u32, recursive: bool) -> bool {
        let Some(rec) = self.records.get(rec_idx as usize) else {
            return false;
        };
        if rec.is_volume_root() {
            return false;
        }
        if !recursive {
            return rec.parent_idx == scope_dir_idx;
        }
        if let Some(&end) = self.subtree_end.get(scope_dir_idx as usize) {
            return rec_idx > scope_dir_idx && rec_idx < end;
        }
        let mut cur = rec.parent_idx;
        let mut steps = 0usize;
        while cur != u32::MAX && steps < K_MAX_PATH_DEPTH {
            if cur == scope_dir_idx {
                return true;
            }
            let Some(parent) = self.records.get(cur as usize) else {
                break;
            };
            if parent.parent_idx == cur {
                break;
            }
            cur = parent.parent_idx;
            steps += 1;
        }
        false
    }

    /// Resolves the parent folder path of `rec_idx` using a per-query `DirCache` (UFFS pattern).
    /// Returns the directory path (e.g. `D:\Documents\tryPython\FastFiles-rs` or `C:\`).
    pub fn resolve_folder_cached(
        &self,
        rec_idx: u32,
        dir_cache: &mut HashMap<u32, String>,
    ) -> String {
        let Some(rec) = self.records.get(rec_idx as usize) else {
            return String::new();
        };
        let parent_idx = rec.parent_idx;
        if rec.is_volume_root() || parent_idx == u32::MAX {
            return self
                .volumes
                .get(rec.volume_idx as usize)
                .map(|v| format!("{}\\", v.prefix))
                .unwrap_or_default();
        }
        self.resolve_dir_path_cached(parent_idx, dir_cache)
    }

    /// Resolves the full directory path of directory slot `dir_idx` with memoization.
    pub fn resolve_dir_path_cached(
        &self,
        dir_idx: u32,
        dir_cache: &mut HashMap<u32, String>,
    ) -> String {
        if let Some(cached) = dir_cache.get(&dir_idx) {
            return cached.clone();
        }

        // Collect ancestor chain up to the first cached ancestor or volume root.
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut cur = dir_idx;
        let mut base_path: Option<String> = None;
        let mut steps = 0usize;
        while cur != u32::MAX && steps < K_MAX_PATH_DEPTH {
            if let Some(cached) = dir_cache.get(&cur) {
                base_path = Some(cached.clone());
                break;
            }
            let Some(rec) = self.records.get(cur as usize) else {
                break;
            };
            if rec.is_volume_root() || rec.parent_idx == cur || rec.parent_idx == u32::MAX {
                let prefix = self
                    .volumes
                    .get(rec.volume_idx as usize)
                    .map(|v| v.prefix.as_str())
                    .unwrap_or("");
                let root_str = if prefix.is_empty() {
                    String::new()
                } else {
                    format!("{prefix}\\")
                };
                dir_cache.insert(cur, root_str.clone());
                base_path = Some(root_str);
                break;
            }
            chain.push(cur);
            cur = rec.parent_idx;
            steps += 1;
        }

        let mut path = base_path.unwrap_or_else(|| {
            self.records
                .get(dir_idx as usize)
                .and_then(|r| self.volumes.get(r.volume_idx as usize))
                .map(|v| format!("{}\\", v.prefix))
                .unwrap_or_default()
        });

        for &node_idx in chain.iter().rev() {
            let rec = &self.records[node_idx as usize];
            let seg = self.name_utf8_at(rec);
            if !seg.is_empty() {
                if !path.is_empty() && !path.ends_with('\\') {
                    path.push('\\');
                }
                path.push_str(seg);
            }
            dir_cache.insert(node_idx, path.clone());
        }

        path
    }

    /// Builds a [`CompactSearchIndex`] directly from an in-memory [`Projection`] plus resolved
    /// volume prefixes (`volume_row_id -> (VolumeKey, prefix_utf8, available)`).
    pub fn build_from_projection(
        projection: &Projection,
        volumes_meta: &[(VolumeRowId, VolumeKey, String, bool)],
        source_db_size: u64,
        built_epoch: u64,
    ) -> Self {
        let mut vol_index_map: HashMap<VolumeRowId, u16> =
            HashMap::with_capacity(volumes_meta.len());
        let mut volumes: Vec<CompactVolumeInfo> = Vec::with_capacity(volumes_meta.len());
        for (row_id, key, prefix, available) in volumes_meta {
            if let Ok(vidx) = u16::try_from(volumes.len()) {
                vol_index_map.insert(*row_id, vidx);
                volumes.push(CompactVolumeInfo {
                    row_id: *row_id,
                    key: *key,
                    prefix: prefix.clone(),
                    root_idx: u32::MAX,
                    available: *available,
                });
            }
        }

        let est_rows = projection.entry_count();
        let mut records: Vec<CompactRecord> = Vec::with_capacity(est_rows);
        let mut names_utf8: Vec<u8> = Vec::with_capacity(est_rows.saturating_mul(24));
        let mut key_to_slot: FlatHashMap<EntryKey, u32> = FlatHashMap::new();
        key_to_slot.reserve(est_rows);
        let mut raw_parents: Vec<(VolumeRowId, FileId)> = Vec::with_capacity(est_rows);

        let mut ext_interner = FastExtInterner::new();
        let mut utf8_scratch = String::with_capacity(128);
        let mut folded_scratch: Vec<u8> = Vec::with_capacity(128);

        projection.for_each_entry_value(|entry| {
            let Some(&vol_idx) = vol_index_map.get(&entry.volume_row_id) else {
                return;
            };
            let is_root = entry.parent_frn == entry.frn;
            let name_u16 = projection.names().get(entry.name_id);
            let Ok(name_offset) = u32::try_from(names_utf8.len()) else {
                return;
            };
            let name_is_ascii = entry.name_is_ascii;
            folded_scratch.clear();
            let (name_len, exceptional) = if name_is_ascii {
                let len = name_u16.len().min(u16::MAX as usize);
                names_utf8.reserve(len);
                folded_scratch.reserve(len);
                for &u in &name_u16[..len] {
                    let b = u as u8;
                    names_utf8.push(b);
                    folded_scratch.push(if b.is_ascii_uppercase() { b + 0x20 } else { b });
                }
                (len as u16, false)
            } else {
                utf8_scratch.clear();
                for decoded in char::decode_utf16(name_u16.iter().copied()) {
                    utf8_scratch.push(decoded.unwrap_or(char::REPLACEMENT_CHARACTER));
                }
                let raw = utf8_scratch.as_bytes();
                let len = raw.len().min(u16::MAX as usize);
                let slice = &raw[..len];
                names_utf8.extend_from_slice(slice);
                folded_scratch.extend(
                    slice
                        .iter()
                        .map(|&b| if b.is_ascii_uppercase() { b + 0x20 } else { b }),
                );
                (len as u16, name_requires_candidate_side_set(name_u16))
            };

            let is_dir = (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;

            let mut flags = 0u16;
            if is_dir {
                flags |= K_COMPACT_FLAG_IS_DIR;
            }
            if entry.allocated_size_known {
                flags |= K_COMPACT_FLAG_ALLOC_KNOWN;
            }
            if name_is_ascii {
                flags |= K_COMPACT_FLAG_NAME_ASCII;
            }
            if is_root {
                flags |= K_COMPACT_FLAG_IS_VOLUME_ROOT;
            }
            if exceptional {
                flags |= K_COMPACT_FLAG_EXCEPTIONAL_FOLD;
            }

            let ext_id = if !is_dir && !is_root {
                ext_interner.intern(&folded_scratch)
            } else {
                0
            };

            let char_mask = compute_folded_bytes_char_mask(&folded_scratch, name_is_ascii);

            let slot = records.len() as u32;
            if is_root {
                volumes[vol_idx as usize].root_idx = slot;
            }
            key_to_slot.insert(EntryKey::new(entry.volume_row_id, entry.frn), slot);
            raw_parents.push((entry.volume_row_id, entry.parent_frn));
            records.push(CompactRecord {
                volume_idx: vol_idx,
                ext_id,
                name_len,
                flags,
                name_offset,
                parent_idx: u32::MAX,
                frn_low: entry.frn.low,
                frn_high: entry.frn.high,
                size_bytes: entry.size_bytes,
                allocated_size_bytes: entry.allocated_size_bytes,
                modified_time: entry.last_modified_time,
                created_time: entry.creation_time,
                char_mask,
            });
        });

        finalize_compact_index(
            volumes,
            records,
            names_utf8,
            key_to_slot,
            raw_parents,
            ext_interner.ext_names,
            ext_interner.ext_counts,
            source_db_size,
            built_epoch,
        )
    }

    /// Builds a [`CompactSearchIndex`] directly from SQLite [`Store`] in one sequential UTF-8 scan
    /// per volume (skipping redundant `COUNT(*)` pre-scans and UTF-16 intermediate allocations).
    pub fn build_from_store(
        store: &Store,
        volumes_meta: &[(VolumeRowId, VolumeKey, String, bool)],
        source_db_size: u64,
        built_epoch: u64,
    ) -> Self {
        let mut volumes: Vec<CompactVolumeInfo> = Vec::with_capacity(volumes_meta.len());
        for (row_id, key, prefix, available) in volumes_meta {
            volumes.push(CompactVolumeInfo {
                row_id: *row_id,
                key: *key,
                prefix: prefix.clone(),
                root_idx: u32::MAX,
                available: *available,
            });
        }

        // Exact row-count pre-allocation via `Store::count_entries` for available volumes avoids
        // both 2x Vec/FlatHashMap growth spikes and permanent over-allocation slack when offline
        // volumes occupy most of `source_db_size`.
        let known_rows: u64 = volumes
            .iter()
            .filter(|cv| cv.available && !cv.prefix.is_empty())
            .map(|cv| store.count_entries(cv.row_id))
            .sum();
        let est_rows = if known_rows > 0 {
            (known_rows as usize).clamp(4096, 4_000_000)
        } else if source_db_size > 0 {
            ((source_db_size / 210) as usize).clamp(4096, 4_000_000)
        } else {
            16_384
        };

        let mut records: Vec<CompactRecord> = Vec::with_capacity(est_rows);
        let mut names_utf8: Vec<u8> = Vec::with_capacity(est_rows.saturating_mul(24));
        let mut key_to_slot: FlatHashMap<EntryKey, u32> = FlatHashMap::new();
        key_to_slot.reserve(est_rows);
        let mut raw_parents: Vec<(VolumeRowId, FileId)> = Vec::with_capacity(est_rows);

        let mut ext_interner = FastExtInterner::new();
        let mut folded_scratch: Vec<u8> = Vec::with_capacity(128);

        for (v_i, vol) in volumes.iter_mut().enumerate() {
            if !vol.available || vol.prefix.is_empty() {
                continue;
            }
            let Ok(vol_idx) = u16::try_from(v_i) else {
                break;
            };
            let vol_row_id = vol.row_id;
            let mut u16_scratch: Vec<u16> = Vec::with_capacity(64);
            let _ = store.for_each_entry_utf8(vol_row_id, |rec| {
                let is_root = rec.parent_id == rec.id;
                let Ok(name_offset) = u32::try_from(names_utf8.len()) else {
                    return;
                };
                let name_is_ascii = rec.name_bytes.is_ascii();
                folded_scratch.clear();
                let (name_len, exceptional) = if name_is_ascii {
                    let len = rec.name_bytes.len().min(u16::MAX as usize);
                    let slice = &rec.name_bytes[..len];
                    names_utf8.extend_from_slice(slice);
                    folded_scratch.extend(
                        slice
                            .iter()
                            .map(|&b| if b.is_ascii_uppercase() { b + 0x20 } else { b }),
                    );
                    (len as u16, false)
                } else {
                    let cow = String::from_utf8_lossy(rec.name_bytes);
                    let raw = cow.as_bytes();
                    let len = raw.len().min(u16::MAX as usize);
                    let slice = &raw[..len];
                    names_utf8.extend_from_slice(slice);
                    folded_scratch.extend(
                        slice
                            .iter()
                            .map(|&b| if b.is_ascii_uppercase() { b + 0x20 } else { b }),
                    );
                    u16_scratch.clear();
                    u16_scratch.extend(cow.encode_utf16());
                    (len as u16, name_requires_candidate_side_set(&u16_scratch))
                };

                let is_dir = (rec.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;

                let mut flags = 0u16;
                if is_dir {
                    flags |= K_COMPACT_FLAG_IS_DIR;
                }
                if rec.allocated_size_known {
                    flags |= K_COMPACT_FLAG_ALLOC_KNOWN;
                }
                if name_is_ascii {
                    flags |= K_COMPACT_FLAG_NAME_ASCII;
                }
                if is_root {
                    flags |= K_COMPACT_FLAG_IS_VOLUME_ROOT;
                }
                if exceptional {
                    flags |= K_COMPACT_FLAG_EXCEPTIONAL_FOLD;
                }

                let ext_id = if !is_dir && !is_root {
                    ext_interner.intern(&folded_scratch)
                } else {
                    0
                };

                let char_mask = compute_folded_bytes_char_mask(&folded_scratch, name_is_ascii);

                let slot = records.len() as u32;
                if is_root {
                    vol.root_idx = slot;
                }
                key_to_slot.insert(EntryKey::new(vol_row_id, rec.id), slot);
                raw_parents.push((vol_row_id, rec.parent_id));
                records.push(CompactRecord {
                    volume_idx: vol_idx,
                    ext_id,
                    name_len,
                    flags,
                    name_offset,
                    parent_idx: u32::MAX,
                    frn_low: rec.id.low,
                    frn_high: rec.id.high,
                    size_bytes: rec.size_bytes,
                    allocated_size_bytes: rec.allocated_size_bytes,
                    modified_time: rec.last_modified_time,
                    created_time: rec.creation_time,
                    char_mask,
                });
            });
        }

        finalize_compact_index(
            volumes,
            records,
            names_utf8,
            key_to_slot,
            raw_parents,
            ext_interner.ext_names,
            ext_interner.ext_counts,
            source_db_size,
            built_epoch,
        )
    }
}

/// Fast extension interner using `FlatHashMap<u64, u16>` for `<= 8`-byte extensions (99.9%+ of
/// files) and falling back to `HashMap<String, u16>` only for longer extensions.
struct FastExtInterner {
    short_map: FlatHashMap<u64, u16>,
    long_map: HashMap<String, u16>,
    ext_names: Vec<String>,
    ext_counts: Vec<u32>,
}

impl FastExtInterner {
    fn new() -> Self {
        let mut short_map = FlatHashMap::new();
        short_map.reserve(512);
        Self {
            short_map,
            long_map: HashMap::new(),
            ext_names: Vec::with_capacity(512),
            ext_counts: Vec::with_capacity(512),
        }
    }

    #[inline]
    fn intern(&mut self, folded_bytes: &[u8]) -> u16 {
        let Some(dot_pos) = folded_bytes.iter().rposition(|&b| b == b'.') else {
            return 0;
        };
        if dot_pos == 0 || dot_pos + 1 >= folded_bytes.len() {
            return 0;
        }
        let ext_slice = &folded_bytes[dot_pos + 1..];
        let elen = ext_slice.len();
        if elen > 24
            || !ext_slice
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return 0;
        }
        if elen <= 8 {
            let mut packed = 0u64;
            for (i, &b) in ext_slice.iter().enumerate() {
                packed |= u64::from(b) << (i * 8);
            }
            if let Some(&id) = self.short_map.get(&packed) {
                self.ext_counts[(id - 1) as usize] =
                    self.ext_counts[(id - 1) as usize].saturating_add(1);
                return id;
            }
            if self.ext_names.len() >= (u16::MAX as usize - 1) {
                return 0;
            }
            let Ok(ext_str) = std::str::from_utf8(ext_slice) else {
                return 0;
            };
            let new_id = (self.ext_names.len() + 1) as u16;
            self.short_map.insert(packed, new_id);
            self.ext_names.push(ext_str.to_owned());
            self.ext_counts.push(1);
            return new_id;
        }
        let Ok(ext_str) = std::str::from_utf8(ext_slice) else {
            return 0;
        };
        if let Some(&id) = self.long_map.get(ext_str) {
            self.ext_counts[(id - 1) as usize] =
                self.ext_counts[(id - 1) as usize].saturating_add(1);
            return id;
        }
        if self.ext_names.len() >= (u16::MAX as usize - 1) {
            return 0;
        }
        let new_id = (self.ext_names.len() + 1) as u16;
        let owned = ext_str.to_owned();
        self.long_map.insert(owned.clone(), new_id);
        self.ext_names.push(owned);
        self.ext_counts.push(1);
        new_id
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_compact_index(
    mut volumes: Vec<CompactVolumeInfo>,
    mut records: Vec<CompactRecord>,
    names_utf8: Vec<u8>,
    key_to_slot: FlatHashMap<EntryKey, u32>,
    raw_parents: Vec<(VolumeRowId, FileId)>,
    ext_names_unsorted: Vec<String>,
    ext_counts_unsorted: Vec<u32>,
    source_db_size: u64,
    built_epoch: u64,
) -> CompactSearchIndex {
    let n = records.len();

    // 1. Resolve initial `parent_idx` + count children per parent in one pass.
    let mut temp_child_counts = vec![0u32; n];
    for (i, rec) in records.iter_mut().enumerate() {
        if rec.is_volume_root() {
            rec.parent_idx = u32::MAX;
            continue;
        }
        let (vol_id, parent_frn) = raw_parents[i];
        if let Some(&p_slot) = key_to_slot.get(&EntryKey::new(vol_id, parent_frn))
            && p_slot as usize != i
        {
            rec.parent_idx = p_slot;
            temp_child_counts[p_slot as usize] =
                temp_child_counts[p_slot as usize].saturating_add(1);
        }
    }
    drop(key_to_slot);
    drop(raw_parents);

    // 2. Build temporary CSR children on initial order to drive DFS pre-order traversal.
    let mut temp_offsets = Vec::with_capacity(n + 1);
    let mut running_children = 0u32;
    for &c in &temp_child_counts {
        temp_offsets.push(running_children);
        running_children = running_children.saturating_add(c);
    }
    temp_offsets.push(running_children);
    let mut temp_write = temp_offsets[..n].to_vec();
    let mut temp_values = vec![0u32; running_children as usize];
    for (i, rec) in records.iter().enumerate() {
        let p = rec.parent_idx;
        if p != u32::MAX && (p as usize) < n {
            let wp = &mut temp_write[p as usize];
            let pos = *wp as usize;
            if pos < temp_values.len() {
                temp_values[pos] = i as u32;
                *wp += 1;
            }
        }
    }
    drop(temp_child_counts);
    drop(temp_write);

    // 3. Reorder records into DFS pre-order per volume and compute exact `subtree_end`.
    let mut old_to_new = vec![u32::MAX; n];
    let mut new_to_old: Vec<u32> = Vec::with_capacity(n);
    let mut subtree_end = vec![0u32; n];
    // `(slot, is_exit)` — when `is_exit` is true, `slot` is the new DFS index being closed.
    let mut dfs_stack: Vec<(u32, bool)> = Vec::with_capacity(1024);

    let run_dfs = |start_old: u32,
                   old_to_new: &mut [u32],
                   new_to_old: &mut Vec<u32>,
                   subtree_end: &mut [u32],
                   dfs_stack: &mut Vec<(u32, bool)>| {
        dfs_stack.push((start_old, false));
        while let Some((slot, is_exit)) = dfs_stack.pop() {
            if is_exit {
                subtree_end[slot as usize] = new_to_old.len() as u32;
                continue;
            }
            if old_to_new[slot as usize] != u32::MAX {
                continue;
            }
            let new_idx = new_to_old.len() as u32;
            old_to_new[slot as usize] = new_idx;
            new_to_old.push(slot);
            dfs_stack.push((new_idx, true));

            let cs = temp_offsets[slot as usize] as usize;
            let ce = temp_offsets[slot as usize + 1] as usize;
            for &child_old in temp_values[cs..ce].iter().rev() {
                if old_to_new[child_old as usize] == u32::MAX {
                    dfs_stack.push((child_old, false));
                }
            }
        }
    };

    for vol in &volumes {
        if vol.root_idx != u32::MAX
            && (vol.root_idx as usize) < n
            && old_to_new[vol.root_idx as usize] == u32::MAX
        {
            run_dfs(
                vol.root_idx,
                &mut old_to_new,
                &mut new_to_old,
                &mut subtree_end,
                &mut dfs_stack,
            );
        }
    }
    // Emit any orphan nodes (missing parents or cycles) so no record is ever dropped.
    for old_i in 0..n {
        if old_to_new[old_i] == u32::MAX {
            run_dfs(
                old_i as u32,
                &mut old_to_new,
                &mut new_to_old,
                &mut subtree_end,
                &mut dfs_stack,
            );
        }
    }
    drop(temp_offsets);
    drop(temp_values);
    drop(dfs_stack);

    for vol in &mut volumes {
        if vol.root_idx != u32::MAX && (vol.root_idx as usize) < n {
            vol.root_idx = old_to_new[vol.root_idx as usize];
        }
    }

    // Reorder `names_utf8` into DFS order while rewriting `name_offset` & `parent_idx`
    // directly on `records`, then permute `records` in place via `new_to_old` cycles.
    // Eliminates a duplicate 36+ MiB `Vec<CompactRecord>` allocation at cold-build peak RSS.
    let mut ordered_names_utf8: Vec<u8> = Vec::with_capacity(names_utf8.len());
    for &old_idx in &new_to_old {
        let rec = &mut records[old_idx as usize];
        if rec.parent_idx != u32::MAX && (rec.parent_idx as usize) < n {
            rec.parent_idx = old_to_new[rec.parent_idx as usize];
        }
        let old_off = rec.name_offset as usize;
        let len = rec.name_len as usize;
        if len > 0 && old_off + len <= names_utf8.len() {
            rec.name_offset = ordered_names_utf8.len() as u32;
            ordered_names_utf8.extend_from_slice(&names_utf8[old_off..old_off + len]);
        } else {
            rec.name_offset = 0;
            rec.name_len = 0;
        }
    }
    drop(names_utf8);
    drop(old_to_new);

    for start in 0..n {
        let first_src = new_to_old[start];
        if first_src == u32::MAX || first_src as usize == start {
            new_to_old[start] = u32::MAX;
            continue;
        }
        let saved = records[start];
        let mut dst = start;
        loop {
            let src = new_to_old[dst] as usize;
            new_to_old[dst] = u32::MAX;
            if src == start {
                records[dst] = saved;
                break;
            }
            records[dst] = records[src];
            dst = src;
        }
    }
    drop(new_to_old);
    let mut ordered_records = records;
    let names_utf8 = ordered_names_utf8;
    // Build `names_folded` via SWAR only AFTER the pre-DFS copies have been freed,
    // cutting peak cold-build RAM by ~24-30 MiB on 500k+ corpora.
    let names_folded = crate::compact_cache::fold_ascii_bytes_swar(&names_utf8);

    // 4. Build final CSR children index on the DFS-ordered records.
    let mut child_counts = vec![0u32; n];
    for rec in &ordered_records {
        let p = rec.parent_idx;
        if p != u32::MAX && (p as usize) < n {
            child_counts[p as usize] = child_counts[p as usize].saturating_add(1);
        }
    }
    let mut child_offsets = Vec::with_capacity(n + 1);
    let mut final_children_total = 0u32;
    for &c in &child_counts {
        child_offsets.push(final_children_total);
        final_children_total = final_children_total.saturating_add(c);
    }
    child_offsets.push(final_children_total);
    let mut child_write = child_offsets[..n].to_vec();
    let mut child_values = vec![0u32; final_children_total as usize];
    for (i, rec) in ordered_records.iter().enumerate() {
        let p = rec.parent_idx;
        if p != u32::MAX && (p as usize) < n {
            let wp = &mut child_write[p as usize];
            let pos = *wp as usize;
            if pos < child_values.len() {
                child_values[pos] = i as u32;
                *wp += 1;
            }
        }
    }
    drop(child_counts);
    drop(child_write);

    // 5. Canonicalize extension IDs in sorted order and build CSR ExtensionIndex on DFS order.
    let ext_len = ext_names_unsorted.len();
    let mut ext_order: Vec<usize> = (0..ext_len).collect();
    ext_order.sort_unstable_by(|&a, &b| ext_names_unsorted[a].cmp(&ext_names_unsorted[b]));
    let mut old_to_new_ext: Vec<u16> = vec![0u16; ext_len + 1];
    let mut sorted_ext_names: Vec<String> = Vec::with_capacity(ext_len);
    let mut ext_offsets: Vec<u32> = Vec::with_capacity(ext_len + 1);
    let mut ext_running = 0u32;
    for (new_i, &old_i) in ext_order.iter().enumerate() {
        old_to_new_ext[old_i + 1] = (new_i + 1) as u16;
        sorted_ext_names.push(ext_names_unsorted[old_i].clone());
        ext_offsets.push(ext_running);
        ext_running = ext_running.saturating_add(ext_counts_unsorted[old_i]);
    }
    ext_offsets.push(ext_running);

    let mut ext_write = ext_offsets[..ext_len].to_vec();
    let mut ext_values = vec![0u32; ext_running as usize];
    for (i, rec) in ordered_records.iter_mut().enumerate() {
        if rec.ext_id != 0 {
            let new_id = old_to_new_ext[rec.ext_id as usize];
            rec.ext_id = new_id;
            if new_id != 0 {
                let wp = &mut ext_write[(new_id - 1) as usize];
                let pos = *wp as usize;
                if pos < ext_values.len() {
                    ext_values[pos] = i as u32;
                    *wp += 1;
                }
            }
        }
    }
    let extensions = CsrExtensionIndex {
        ext_names: sorted_ext_names,
        offsets: ext_offsets,
        values: ext_values,
    };

    // 6. Build CSR TrigramIndex in parallel on DFS-ordered records.
    let mut trigrams = CsrTrigramIndex::build(&ordered_records, &names_folded);
    let mut names_utf8 = names_utf8;
    let mut names_folded = names_folded;
    let mut extensions = extensions;

    // Release any pre-allocation slack from long-lived compact buffers so steady-state RSS
    // stays proportional to live records across repeated rebuilds.
    ordered_records.shrink_to_fit();
    names_utf8.shrink_to_fit();
    names_folded.shrink_to_fit();
    subtree_end.shrink_to_fit();
    child_offsets.shrink_to_fit();
    child_values.shrink_to_fit();
    trigrams.keys.shrink_to_fit();
    trigrams.offsets.shrink_to_fit();
    trigrams.values.shrink_to_fit();
    trigrams.pruned_keys.shrink_to_fit();
    trigrams.exceptional.shrink_to_fit();
    extensions.ext_names.shrink_to_fit();
    extensions.offsets.shrink_to_fit();
    extensions.values.shrink_to_fit();

    CompactSearchIndex {
        source_db_size,
        source_db_mtime_100ns: 0,
        source_db_change_counter: 0,
        source_entries_digest: 0,
        built_epoch,
        volumes,
        records: ordered_records,
        names_utf8,
        names_folded,
        subtree_end,
        child_offsets,
        child_values,
        trigrams,
        extensions,
    }
}

/// Computes the 64-bit ASCII-folded character presence bitmask (compatible with `Projection`).
#[inline]
pub fn compute_folded_bytes_char_mask(folded_bytes: &[u8], is_ascii: bool) -> u64 {
    let mut mask = if is_ascii { 0u64 } else { 1u64 << 63 };
    for &b in folded_bytes {
        if b < 0x80 {
            mask |= CHAR_MASK_LUT[b as usize];
        } else {
            mask |= 1u64 << 63;
        }
    }
    mask
}

/// Computes the required 64-bit char bitmask for a lowercase ASCII needle slice.
#[inline]
pub fn compute_needle_char_mask(folded_ascii_needle: &[u8]) -> u64 {
    let mut mask = 0u64;
    for &b in folded_ascii_needle {
        if b < 0x80 {
            mask |= CHAR_MASK_LUT[b as usize];
        }
    }
    mask
}

#[inline]
const fn ascii_char_mask_bit(b: u8) -> u32 {
    match b {
        b'a'..=b'z' => (b - b'a') as u32,
        b'0'..=b'9' => 26 + (b - b'0') as u32,
        b'.' => 36,
        b'_' => 37,
        b'-' => 38,
        b' ' => 39,
        _ => 40 + ((b as u32) % 23),
    }
}

#[inline]
fn fold_ascii_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        out.push(if b.is_ascii_uppercase() {
            (b + 0x20) as char
        } else {
            b as char
        });
    }
    out
}

/// Galloping/merge intersection for two sorted `u32` posting slices.
/// Uses exponential (galloping) search when `right.len() >= left.len() * 8`.
pub fn intersect_sorted_gallop(out: &mut Vec<u32>, left: &[u32], right: &[u32]) {
    if left.is_empty() || right.is_empty() {
        return;
    }
    let (short, long) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };

    if long.len() >= short.len().saturating_mul(8) {
        let mut lo = 0usize;
        for &target in short {
            if lo >= long.len() {
                break;
            }
            if long[lo] == target {
                out.push(target);
                lo += 1;
                continue;
            }
            if long[lo] > target {
                continue;
            }
            // Exponential gallop forward to bracket `target`.
            let mut step = 1usize;
            let mut hi = lo + 1;
            while hi < long.len() && long[hi] < target {
                lo = hi;
                step <<= 1;
                hi = (lo + step).min(long.len());
            }
            match long[lo..hi].binary_search(&target) {
                Ok(rel) => {
                    out.push(target);
                    lo = lo + rel + 1;
                }
                Err(rel) => {
                    lo += rel;
                }
            }
        }
    } else {
        let mut i = 0usize;
        let mut j = 0usize;
        while i < short.len() && j < long.len() {
            match short[i].cmp(&long[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    out.push(short[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
    }
}

fn union_sorted(out: &mut Vec<u32>, left: &[u32], right: &[u32]) {
    let mut i = 0usize;
    let mut j = 0usize;
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => {
                out.push(left[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(right[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
    if i < left.len() {
        out.extend_from_slice(&left[i..]);
    }
    if j < right.len() {
        out.extend_from_slice(&right[j..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry_record::EntryRecord;

    fn make_rec(frn: u64, parent: u64, name: &str, is_dir: bool) -> EntryRecord {
        EntryRecord {
            id: FileId::from_ntfs(frn),
            parent_id: FileId::from_ntfs(parent),
            name: name.encode_utf16().collect(),
            size_bytes: if is_dir { 0 } else { 1024 },
            allocated_size_bytes: if is_dir { 0 } else { 4096 },
            allocated_size_known: true,
            creation_time: 100,
            last_modified_time: 200,
            last_access_time: 300,
            attributes: if is_dir {
                K_FILE_ATTRIBUTE_DIRECTORY
            } else {
                0x20
            },
        }
    }

    #[test]
    fn compact_index_trigram_extension_subtree_and_path_resolution() {
        let mut proj = Projection::new();
        let vol_id = VolumeRowId(1);
        let key = VolumeKey::new([7u8; 16], 42);
        proj.upsert(vol_id, &make_rec(5, 5, "D:", true));
        proj.upsert(vol_id, &make_rec(10, 5, "Documents", true));
        proj.upsert(vol_id, &make_rec(20, 10, "FastFiles-rs", true));
        proj.upsert(vol_id, &make_rec(30, 20, "Cargo.toml", false));
        proj.upsert(vol_id, &make_rec(31, 20, "README.md", false));
        proj.upsert(vol_id, &make_rec(32, 10, "report.pdf", false));

        let idx = CompactSearchIndex::build_from_projection(
            &proj,
            &[(vol_id, key, "D:".to_owned(), true)],
            1234,
            9,
        );
        assert_eq!(idx.record_count(), 6);
        assert_eq!(idx.subtree_end.len(), 6);

        // Trigram lookup for "cargo"
        let needle: Vec<u16> = "cargo".encode_utf16().collect();
        let TrigramLookup::Candidates(cands) = idx.trigrams.lookup_terms(&[&needle], 1024) else {
            panic!("expected trigram candidates");
        };
        assert_eq!(cands.len(), 1);
        assert_eq!(
            idx.name_utf8_at(&idx.records[cands[0] as usize]),
            "Cargo.toml"
        );

        // Extension lookup for "toml"
        let ext_hits = idx.extensions.lookup_extensions(&["toml"], 1024).unwrap();
        assert_eq!(ext_hits, cands);

        // Absent trigram -> instant empty
        let miss: Vec<u16> = "zzzzq".encode_utf16().collect();
        assert_eq!(
            idx.trigrams.lookup_terms(&[&miss], 1024),
            TrigramLookup::Candidates(Vec::new())
        );

        // Subtree lookup, contiguous DFS range, & DirCache path resolution
        let doc_idx = idx.find_dir_index_by_path(r"D:\Documents").expect("docs");
        let dir_idx = idx
            .find_dir_index_by_path(r"D:\Documents\FastFiles-rs")
            .expect("find dir");
        assert!(idx.is_in_subtree(cands[0], doc_idx, true));
        assert!(!idx.is_in_subtree(cands[0], doc_idx, false));
        assert!(idx.is_in_subtree(cands[0], dir_idx, true));
        assert!(idx.is_in_subtree(cands[0], dir_idx, false));

        let (start, end) = idx.subtree_range(dir_idx).expect("range");
        assert_eq!(end - start, 2); // Cargo.toml + README.md
        let (doc_start, doc_end) = idx.subtree_range(doc_idx).expect("doc range");
        assert_eq!(doc_end - doc_start, 4); // FastFiles-rs + Cargo.toml + README.md + report.pdf

        let mut cache = HashMap::new();
        assert_eq!(
            idx.resolve_folder_cached(cands[0], &mut cache),
            r"D:\Documents\FastFiles-rs"
        );
    }

    #[test]
    fn parallel_dense_trigram_builder_produces_strictly_sorted_postings_and_matches_small() {
        let mut proj = Projection::new();
        let vol_id = VolumeRowId(1);
        let key = VolumeKey::new([9u8; 16], 11);
        proj.upsert(vol_id, &make_rec(5, 5, "C:", true));
        proj.upsert(vol_id, &make_rec(10, 5, "Src", true));
        // > 8192 records exercises the parallel dense ASCII trigram + rare fallback builder.
        for i in 0..10_000u64 {
            let name = if i % 100 == 0 {
                format!("café_module_{i:05}.rs")
            } else if i % 50 == 0 {
                format!("UPPER_Test_{i:05}.TOML")
            } else {
                format!("alpha_beta_{i:05}.rs")
            };
            proj.upsert(vol_id, &make_rec(100 + i, 10, &name, false));
        }

        let idx = CompactSearchIndex::build_from_projection(
            &proj,
            &[(vol_id, key, "C:".to_owned(), true)],
            0,
            1,
        );
        assert_eq!(idx.record_count(), 10_002);

        // Verify keys are strictly sorted and every posting list is strictly sorted.
        for w in idx.trigrams.keys.windows(2) {
            assert!(w[0] < w[1]);
        }
        for ki in 0..idx.trigrams.keys.len() {
            let s = idx.trigrams.offsets[ki] as usize;
            let e = idx.trigrams.offsets[ki + 1] as usize;
            let posting = &idx.trigrams.values[s..e];
            assert!(!posting.is_empty());
            for w in posting.windows(2) {
                assert!(w[0] < w[1], "unsorted posting in ki={ki}");
            }
        }

        // Cross-check parallel builder output against build_small reference on the same records.
        let small = CsrTrigramIndex::build_small(&idx.records, &idx.names_folded);
        assert_eq!(idx.trigrams.keys, small.keys);
        assert_eq!(idx.trigrams.offsets, small.offsets);
        assert_eq!(idx.trigrams.values, small.values);
        assert_eq!(idx.trigrams.pruned_keys, small.pruned_keys);
        assert_eq!(idx.trigrams.exceptional, small.exceptional);
    }
}
