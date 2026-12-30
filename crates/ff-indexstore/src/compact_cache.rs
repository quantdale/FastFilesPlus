//! Atomic binary disk cache (`fastfiles.ffidx`) for [`CompactSearchIndex`] (format `K_CACHE_VERSION`).
//!
//! Enables fast cold-start search readiness across 1M+ entries without waiting for SQLite
//! `PRAGMA quick_check` or row-by-row projection rebuilds. Uses streaming bulk little-endian
//! serialization (zero giant intermediate payload allocation), 4-way unrolled 64-bit integrity
//! checksumming, SWAR 8-byte ASCII folding on load, and atomic Windows `MoveFileExW` replacement.

use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use crate::compact_index::{
    CompactRecord, CompactSearchIndex, CompactVolumeInfo, CsrExtensionIndex, CsrTrigramIndex,
};
use crate::identity::{VolumeKey, VolumeRowId};

const K_CACHE_MAGIC: &[u8; 8] = b"FFIDX005";
const K_CACHE_VERSION: u32 = 5;
const K_HEADER_BYTES: usize = 64;
const K_RECORD_WIRE_BYTES: usize = 72;

static NEXT_TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

const _: () = assert!(std::mem::size_of::<CompactRecord>() == K_RECORD_WIRE_BYTES);

const K_PRIME_0: u64 = 0x9e37_79b9_7f4a_7c15;
const K_PRIME_1: u64 = 0xbf58_476d_1ce4_e5b9;
const K_PRIME_2: u64 = 0x94d0_49bb_1331_11eb;
const K_PRIME_3: u64 = 0xcbf2_9ce4_8422_2325;

/// 4-way unrolled streaming 64-bit integrity hasher whose output is invariant to chunk boundaries.
struct FastHasher64 {
    h0: u64,
    h1: u64,
    h2: u64,
    h3: u64,
    total_len: u64,
    buf: [u8; 32],
    buf_len: usize,
}

impl FastHasher64 {
    #[inline]
    fn new() -> Self {
        Self {
            h0: K_PRIME_0,
            h1: K_PRIME_1,
            h2: K_PRIME_2,
            h3: K_PRIME_3,
            total_len: 0,
            buf: [0u8; 32],
            buf_len: 0,
        }
    }

    #[inline(always)]
    fn mix_block(&mut self, block: &[u8; 32]) {
        let w0 = u64::from_le_bytes([
            block[0], block[1], block[2], block[3], block[4], block[5], block[6], block[7],
        ]);
        let w1 = u64::from_le_bytes([
            block[8], block[9], block[10], block[11], block[12], block[13], block[14], block[15],
        ]);
        let w2 = u64::from_le_bytes([
            block[16], block[17], block[18], block[19], block[20], block[21], block[22], block[23],
        ]);
        let w3 = u64::from_le_bytes([
            block[24], block[25], block[26], block[27], block[28], block[29], block[30], block[31],
        ]);
        self.h0 = (self.h0 ^ w0).wrapping_mul(K_PRIME_1);
        self.h1 = (self.h1 ^ w1).wrapping_mul(K_PRIME_2);
        self.h2 = (self.h2 ^ w2).wrapping_mul(K_PRIME_0);
        self.h3 = (self.h3 ^ w3).wrapping_mul(K_PRIME_3);
    }

    #[inline]
    fn update(&mut self, mut bytes: &[u8]) {
        self.total_len = self.total_len.wrapping_add(bytes.len() as u64);

        if self.buf_len > 0 {
            let need = 32 - self.buf_len;
            if bytes.len() < need {
                self.buf[self.buf_len..self.buf_len + bytes.len()].copy_from_slice(bytes);
                self.buf_len += bytes.len();
                return;
            }
            self.buf[self.buf_len..32].copy_from_slice(&bytes[..need]);
            let block = self.buf;
            self.mix_block(&block);
            self.buf_len = 0;
            bytes = &bytes[need..];
        }

        let (blocks, rem) = bytes.as_chunks::<32>();
        let mut h0 = self.h0;
        let mut h1 = self.h1;
        let mut h2 = self.h2;
        let mut h3 = self.h3;
        for b in blocks {
            let w0 = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            let w1 = u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
            let w2 = u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]);
            let w3 = u64::from_le_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]]);
            h0 = (h0 ^ w0).wrapping_mul(K_PRIME_1);
            h1 = (h1 ^ w1).wrapping_mul(K_PRIME_2);
            h2 = (h2 ^ w2).wrapping_mul(K_PRIME_0);
            h3 = (h3 ^ w3).wrapping_mul(K_PRIME_3);
        }
        self.h0 = h0;
        self.h1 = h1;
        self.h2 = h2;
        self.h3 = h3;

        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    #[inline]
    fn finish(self) -> u64 {
        let mut h = self.h0
            ^ self.h1.rotate_left(17)
            ^ self.h2.rotate_left(31)
            ^ self.h3.rotate_left(47)
            ^ self.total_len.wrapping_mul(K_PRIME_0);
        let tail = &self.buf[..self.buf_len];
        let (words, rem) = tail.as_chunks::<8>();
        for &w in words {
            h = (h ^ u64::from_le_bytes(w)).wrapping_mul(K_PRIME_1);
        }
        for &b in rem {
            h = (h ^ u64::from(b)).wrapping_mul(K_PRIME_2);
        }
        h ^= h >> 30;
        h = h.wrapping_mul(K_PRIME_1);
        h ^= h >> 27;
        h = h.wrapping_mul(K_PRIME_2);
        h ^ (h >> 31)
    }
}

/// Fast 4-way unrolled 64-bit integrity checksum over a contiguous slice.
#[cfg(test)]
#[inline]
fn fast_checksum_64_v3(bytes: &[u8]) -> u64 {
    let mut hasher = FastHasher64::new();
    hasher.update(bytes);
    hasher.finish()
}

/// Streaming writer that computes `FastHasher64` and tracks byte count on the fly.
struct HashingWriter<W> {
    inner: W,
    hasher: FastHasher64,
    bytes_written: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: FastHasher64::new(),
            bytes_written: 0,
        }
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hasher.update(bytes);
        self.bytes_written = self.bytes_written.wrapping_add(bytes.len() as u64);
        self.inner.write_all(bytes)
    }

    #[inline]
    fn write_u8(&mut self, v: u8) -> io::Result<()> {
        self.write_bytes(&[v])
    }

    #[inline]
    fn write_u16(&mut self, v: u16) -> io::Result<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    #[inline]
    fn write_u32(&mut self, v: u32) -> io::Result<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    #[inline]
    fn write_u64(&mut self, v: u64) -> io::Result<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    #[inline]
    fn write_i64(&mut self, v: i64) -> io::Result<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    fn write_u32_slice(&mut self, slice: &[u32]) -> io::Result<()> {
        self.write_u32(slice.len() as u32)?;
        if slice.is_empty() {
            return Ok(());
        }
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `u32` has no padding or uninitialized bytes and target is little-endian.
            let raw = unsafe {
                std::slice::from_raw_parts(
                    slice.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(slice),
                )
            };
            self.write_bytes(raw)
        }
        #[cfg(not(target_endian = "little"))]
        {
            for &v in slice {
                self.write_u32(v)?;
            }
            Ok(())
        }
    }

    fn write_u64_slice(&mut self, slice: &[u64]) -> io::Result<()> {
        self.write_u32(slice.len() as u32)?;
        if slice.is_empty() {
            return Ok(());
        }
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `u64` has no padding or uninitialized bytes and target is little-endian.
            let raw = unsafe {
                std::slice::from_raw_parts(
                    slice.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(slice),
                )
            };
            self.write_bytes(raw)
        }
        #[cfg(not(target_endian = "little"))]
        {
            for &v in slice {
                self.write_u64(v)?;
            }
            Ok(())
        }
    }

    fn write_records_slice(&mut self, records: &[CompactRecord]) -> io::Result<()> {
        self.write_u32(records.len() as u32)?;
        if records.is_empty() {
            return Ok(());
        }
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `CompactRecord` is `#[repr(C)]` with exact size 72 bytes, zero padding,
            // and all primitive little-endian integer fields.
            let raw = unsafe {
                std::slice::from_raw_parts(
                    records.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(records),
                )
            };
            self.write_bytes(raw)
        }
        #[cfg(not(target_endian = "little"))]
        {
            for r in records {
                self.write_u16(r.volume_idx)?;
                self.write_u16(r.ext_id)?;
                self.write_u16(r.name_len)?;
                self.write_u16(r.flags)?;
                self.write_u32(r.name_offset)?;
                self.write_u32(r.parent_idx)?;
                self.write_u64(r.frn_low)?;
                self.write_u64(r.frn_high)?;
                self.write_u64(r.size_bytes)?;
                self.write_u64(r.allocated_size_bytes)?;
                self.write_u64(r.modified_time)?;
                self.write_u64(r.created_time)?;
                self.write_u64(r.char_mask)?;
            }
            Ok(())
        }
    }
}

/// SWAR 8-bytes-at-a-time ASCII lowercase fold (`'A'..='Z'` -> `'a'..='z'`), preserving all
/// non-ASCII UTF-8 bytes verbatim, writing directly without pre-zeroing the output buffer.
pub(crate) fn fold_ascii_bytes_swar(src: &[u8]) -> Vec<u8> {
    let len = src.len();
    let mut dst: Vec<u8> = Vec::with_capacity(len);
    let spare = &mut dst.spare_capacity_mut()[..len];
    let (src_chunks, src_rem) = src.as_chunks::<8>();
    let chunk_bytes = src_chunks.len() * 8;
    for (i, s) in src_chunks.iter().enumerate() {
        let w = u64::from_ne_bytes(*s);
        let lo = w & 0x7F7F_7F7F_7F7F_7F7F;
        let ge_a = lo.wrapping_add(0x3F3F_3F3F_3F3F_3F3F);
        let gt_z = lo.wrapping_add(0x2525_2525_2525_2525);
        let is_upper_bit7 = (ge_a & !gt_z & !w) & 0x8080_8080_8080_8080;
        let folded = (w | (is_upper_bit7 >> 2)).to_ne_bytes();
        let base = i * 8;
        for j in 0..8 {
            spare[base + j].write(folded[j]);
        }
    }
    for (j, &b) in src_rem.iter().enumerate() {
        spare[chunk_bytes + j].write(if b.is_ascii_uppercase() { b + 0x20 } else { b });
    }
    // SAFETY: Every element in `0..len` was initialized above.
    unsafe {
        dst.set_len(len);
    }
    dst
}

fn atomic_replace_windows(src: &Path, dst: &Path) -> io::Result<()> {
    let mut src_wide: Vec<u16> = src.as_os_str().encode_wide().collect();
    src_wide.push(0);
    let mut dst_wide: Vec<u16> = dst.as_os_str().encode_wide().collect();
    dst_wide.push(0);
    // SAFETY: Both `src_wide` and `dst_wide` are NUL-terminated UTF-16 Windows paths.
    let ok = unsafe {
        MoveFileExW(
            src_wide.as_ptr(),
            dst_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// On-disk freshness fingerprint for a SQLite database file (`fastfiles.db` + `-wal`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DbFileStamp {
    pub size_bytes: u64,
    pub mtime_100ns: u64,
    /// Packed SQLite page-1 header `(file_change_counter << 32) | db_size_pages`.
    pub change_counter: u64,
    /// `true` if a non-empty `-wal` sibling exists (uncheckpointed writes pending).
    pub wal_non_empty: bool,
}

/// Decoded 64-byte v3 header of a `fastfiles.ffidx` file.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactCacheHeader {
    pub record_count: u32,
    pub source_db_size: u64,
    pub source_db_mtime_100ns: u64,
    pub source_db_change_counter: u64,
    pub source_entries_digest: u64,
}

/// Reads the lightweight on-disk freshness stamp of `db_path` (metadata + 32-byte SQLite header +
/// sibling `-wal` size check) without opening SQLite.
pub fn read_db_file_stamp(db_path: &Path) -> Option<DbFileStamp> {
    let meta = fs::metadata(db_path).ok()?;
    let size_bytes = meta.len();
    let mtime_100ns = meta.last_write_time();
    let mut change_counter = 0u64;
    if size_bytes >= 32
        && let Ok(mut f) = fs::File::open(db_path)
    {
        let mut hdr = [0u8; 32];
        if f.read_exact(&mut hdr).is_ok() {
            let file_change = u32::from_be_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
            let page_count = u32::from_be_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]);
            change_counter = (u64::from(file_change) << 32) | u64::from(page_count);
        }
    }
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    let wal_non_empty = fs::metadata(&wal_path).is_ok_and(|m| m.len() > 0);
    Some(DbFileStamp {
        size_bytes,
        mtime_100ns,
        change_counter,
        wal_non_empty,
    })
}

/// Reads and validates the 64-byte header of a `fastfiles.ffidx` file (< 0.1 ms).
pub fn read_compact_cache_header(cache_path: &Path) -> Option<CompactCacheHeader> {
    let mut file = fs::File::open(cache_path).ok()?;
    let file_len = usize::try_from(file.metadata().ok()?.len()).ok()?;
    if file_len < K_HEADER_BYTES {
        return None;
    }
    let mut header = [0u8; K_HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    if &header[0..8] != K_CACHE_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(header[8..12].try_into().ok()?);
    if version != K_CACHE_VERSION {
        return None;
    }
    let record_count = u32::from_le_bytes(header[12..16].try_into().ok()?);
    let source_db_size = u64::from_le_bytes(header[16..24].try_into().ok()?);
    let payload_len = usize::try_from(u64::from_le_bytes(header[24..32].try_into().ok()?)).ok()?;
    if file_len != K_HEADER_BYTES.checked_add(payload_len)? {
        return None;
    }
    let source_db_mtime_100ns = u64::from_le_bytes(header[40..48].try_into().ok()?);
    let source_db_change_counter = u64::from_le_bytes(header[48..56].try_into().ok()?);
    let source_entries_digest = u64::from_le_bytes(header[56..64].try_into().ok()?);
    Some(CompactCacheHeader {
        record_count,
        source_db_size,
        source_db_mtime_100ns,
        source_db_change_counter,
        source_entries_digest,
    })
}

/// Returns `true` iff `cache_path` has a valid v3 header whose on-disk DB freshness stamp
/// (`size`, `mtime`, SQLite `file_change_counter`, and clean WAL) matches `db_path`.
/// Rejects old-format headers (where `mtime == 0`), stale caches, and WAL-dirty databases.
pub fn is_compact_cache_fresh_for_db(cache_path: &Path, db_path: &Path) -> bool {
    let Some(header) = read_compact_cache_header(cache_path) else {
        return false;
    };
    let Some(stamp) = read_db_file_stamp(db_path) else {
        return false;
    };
    !stamp.wal_non_empty
        && header.record_count > 0
        && header.source_db_size == stamp.size_bytes
        && header.source_db_mtime_100ns != 0
        && header.source_db_mtime_100ns == stamp.mtime_100ns
        && header.source_db_change_counter == stamp.change_counter
        && header.source_entries_digest != 0
}

/// Updates the 64-byte DB freshness stamp inside an existing `fastfiles.ffidx` file in place
/// after `Store::close()` settles `fastfiles.db` (e.g. `PRAGMA optimize` + WAL TRUNCATE) so the
/// next launch gets a verified instant warm hit without re-serializing the entire payload.
pub fn refresh_compact_cache_db_stamp(
    cache_path: &Path,
    db_path: &Path,
    expected_entries_digest: u64,
) -> io::Result<bool> {
    if expected_entries_digest == 0 {
        return Ok(false);
    }
    let Some(stamp) = read_db_file_stamp(db_path) else {
        return Ok(false);
    };
    if stamp.wal_non_empty {
        return Ok(false);
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(cache_path)?;
    let mut header = [0u8; K_HEADER_BYTES];
    file.read_exact(&mut header)?;
    if &header[0..8] != K_CACHE_MAGIC {
        return Ok(false);
    }
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap_or([0; 4]));
    if version != K_CACHE_VERSION {
        return Ok(false);
    }
    let stored_digest = u64::from_le_bytes(header[56..64].try_into().unwrap_or([0; 8]));
    if stored_digest != expected_entries_digest {
        return Ok(false);
    }
    header[16..24].copy_from_slice(&stamp.size_bytes.to_le_bytes());
    header[40..48].copy_from_slice(&stamp.mtime_100ns.to_le_bytes());
    header[48..56].copy_from_slice(&stamp.change_counter.to_le_bytes());
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header)?;
    file.flush()?;
    Ok(true)
}

/// Atomically writes `index` to `path` via streaming sibling `.tmp` file + `MoveFileExW`.
pub fn save_compact_cache(path: &Path, index: &CompactSearchIndex) -> io::Result<()> {
    save_compact_cache_with_stamp(
        path,
        index,
        index.source_db_size,
        index.source_db_mtime_100ns,
        index.source_db_change_counter,
        index.source_entries_digest,
    )
}

/// Atomically writes `index` to `path` with explicit DB freshness header fields.
pub fn save_compact_cache_with_stamp(
    path: &Path,
    index: &CompactSearchIndex,
    source_db_size: u64,
    source_db_mtime_100ns: u64,
    source_db_change_counter: u64,
    source_entries_digest: u64,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp_seq = NEXT_TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("ffidx.tmp.{}.{tmp_seq}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let file = fs::File::create(&tmp_path)?;
        let mut buf_writer = BufWriter::with_capacity(256 * 1024, file);
        // Reserve 64-byte header at offset 0.
        buf_writer.write_all(&[0u8; K_HEADER_BYTES])?;

        let mut writer = HashingWriter::new(buf_writer);

        // Section 1: Volumes
        writer.write_u32(index.volumes.len() as u32)?;
        for v in &index.volumes {
            writer.write_i64(v.row_id.0)?;
            writer.write_bytes(&v.key.volume_guid)?;
            writer.write_u32(v.key.serial_number)?;
            writer.write_u32(v.root_idx)?;
            writer.write_u8(u8::from(v.available))?;
            let p_bytes = v.prefix.as_bytes();
            let plen = p_bytes.len().min(u16::MAX as usize);
            writer.write_u16(plen as u16)?;
            writer.write_bytes(&p_bytes[..plen])?;
        }

        // Section 2: CompactRecords (72 bytes each, zero-copy bulk little-endian write)
        writer.write_records_slice(&index.records)?;

        // Section 3: Name arena (original UTF-8 only; `names_folded` rebuilt via SWAR on load)
        writer.write_u64(index.names_utf8.len() as u64)?;
        writer.write_bytes(&index.names_utf8)?;

        // Section 4: DFS subtree_end + CSR Children
        writer.write_u32_slice(&index.subtree_end)?;
        writer.write_u32_slice(&index.child_offsets)?;
        writer.write_u32_slice(&index.child_values)?;

        // Section 5: CSR Trigrams
        writer.write_u64_slice(&index.trigrams.keys)?;
        writer.write_u32_slice(&index.trigrams.offsets)?;
        writer.write_u32_slice(&index.trigrams.values)?;
        writer.write_u64_slice(&index.trigrams.pruned_keys)?;
        writer.write_u32_slice(&index.trigrams.exceptional)?;

        // Section 6: CSR Extensions
        writer.write_u32(index.extensions.ext_names.len() as u32)?;
        for ext in &index.extensions.ext_names {
            let b = ext.as_bytes();
            let len = b.len().min(u16::MAX as usize);
            writer.write_u16(len as u16)?;
            writer.write_bytes(&b[..len])?;
        }
        writer.write_u32_slice(&index.extensions.offsets)?;
        writer.write_u32_slice(&index.extensions.values)?;

        let payload_len = writer.bytes_written;
        let checksum = writer.hasher.finish();
        let mut buf_writer = writer.inner;
        buf_writer.flush()?;

        let mut file = buf_writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        let mut header = [0u8; K_HEADER_BYTES];
        header[0..8].copy_from_slice(K_CACHE_MAGIC);
        header[8..12].copy_from_slice(&K_CACHE_VERSION.to_le_bytes());
        header[12..16].copy_from_slice(&(index.records.len() as u32).to_le_bytes());
        header[16..24].copy_from_slice(&source_db_size.to_le_bytes());
        header[24..32].copy_from_slice(&payload_len.to_le_bytes());
        header[32..40].copy_from_slice(&checksum.to_le_bytes());
        header[40..48].copy_from_slice(&source_db_mtime_100ns.to_le_bytes());
        header[48..56].copy_from_slice(&source_db_change_counter.to_le_bytes());
        header[56..64].copy_from_slice(&source_entries_digest.to_le_bytes());
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        file.flush()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = atomic_replace_windows(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Loads and validates a [`CompactSearchIndex`] from `path` using zero-intermediate-buffer
/// streaming reads directly into the destination vectors while computing the 4-way unrolled
/// checksum on the fly.
///
/// Returns `None` on missing, truncated, incompatible, or checksum-mismatched cache files.
pub fn load_compact_cache(path: &Path) -> Option<CompactSearchIndex> {
    let file = fs::File::open(path).ok()?;
    let file_len = usize::try_from(file.metadata().ok()?.len()).ok()?;
    if file_len < K_HEADER_BYTES {
        return None;
    }

    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut header = [0u8; K_HEADER_BYTES];
    reader.read_exact(&mut header).ok()?;

    if &header[0..8] != K_CACHE_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(header[8..12].try_into().ok()?);
    if version != K_CACHE_VERSION {
        return None;
    }
    let source_db_size = u64::from_le_bytes(header[16..24].try_into().ok()?);
    let payload_len = usize::try_from(u64::from_le_bytes(header[24..32].try_into().ok()?)).ok()?;
    let expected_checksum = u64::from_le_bytes(header[32..40].try_into().ok()?);
    let source_db_mtime_100ns = u64::from_le_bytes(header[40..48].try_into().ok()?);
    let source_db_change_counter = u64::from_le_bytes(header[48..56].try_into().ok()?);
    let source_entries_digest = u64::from_le_bytes(header[56..64].try_into().ok()?);
    if file_len != K_HEADER_BYTES.checked_add(payload_len)? {
        return None;
    }

    let mut cur = StreamReader::new(reader, payload_len);

    // Section 1: Volumes
    let vol_count = cur.read_u32()? as usize;
    if vol_count > 1024 {
        return None;
    }
    let mut volumes = Vec::with_capacity(vol_count);
    for _ in 0..vol_count {
        let row_id = VolumeRowId(cur.read_i64()?);
        let mut guid = [0u8; 16];
        cur.read_exact_buf(&mut guid)?;
        let serial = cur.read_u32()?;
        let root_idx = cur.read_u32()?;
        let available = cur.read_u8()? != 0;
        let plen = cur.read_u16()? as usize;
        let pbytes = cur.read_byte_vec(plen)?;
        let prefix = String::from_utf8(pbytes).ok()?;
        volumes.push(CompactVolumeInfo {
            row_id,
            key: VolumeKey::new(guid, serial),
            prefix,
            root_idx,
            available,
        });
    }

    // Section 2: CompactRecords (direct bulk little-endian read)
    let records = cur.read_records_vec()?;
    let rec_count = records.len();

    // Section 3: Name arena (`names_folded` rebuilt via SWAR 8-byte folding)
    let names_utf8_len = usize::try_from(cur.read_u64()?).ok()?;
    let names_utf8 = cur.read_byte_vec(names_utf8_len)?;
    let names_folded = fold_ascii_bytes_swar(&names_utf8);

    // Section 4: DFS subtree_end + CSR Children
    let subtree_end = cur.read_u32_vec()?;
    if subtree_end.len() != rec_count {
        return None;
    }
    let child_offsets = cur.read_u32_vec()?;
    let child_values = cur.read_u32_vec()?;
    if child_offsets.len() != rec_count + 1 {
        return None;
    }

    // Section 5: CSR Trigrams
    let tri_keys = cur.read_u64_vec()?;
    let tri_offsets = cur.read_u32_vec()?;
    let tri_values = cur.read_u32_vec()?;
    let pruned_keys = cur.read_u64_vec()?;
    let exceptional = cur.read_u32_vec()?;
    if tri_offsets.len() != tri_keys.len() + 1 {
        return None;
    }

    // Section 6: CSR Extensions
    let ext_count = cur.read_u32()? as usize;
    if ext_count > u16::MAX as usize {
        return None;
    }
    let mut ext_names = Vec::with_capacity(ext_count);
    for _ in 0..ext_count {
        let len = cur.read_u16()? as usize;
        let b = cur.read_byte_vec(len)?;
        ext_names.push(String::from_utf8(b).ok()?);
    }
    let ext_offsets = cur.read_u32_vec()?;
    let ext_values = cur.read_u32_vec()?;
    if ext_offsets.len() != ext_names.len() + 1 {
        return None;
    }

    if cur.remaining() != 0 {
        return None;
    }
    if cur.finish_checksum() != expected_checksum {
        return None;
    }

    let unlisted_extensions =
        crate::compact_index::collect_unlisted_extensions(&records, &names_folded);
    Some(CompactSearchIndex {
        source_db_size,
        source_db_mtime_100ns,
        source_db_change_counter,
        source_entries_digest,
        built_epoch: 0,
        volumes,
        records,
        names_utf8,
        names_folded,
        subtree_end,
        child_offsets,
        child_values,
        trigrams: CsrTrigramIndex {
            keys: tri_keys,
            offsets: tri_offsets,
            values: tri_values,
            pruned_keys,
            exceptional,
        },
        extensions: CsrExtensionIndex {
            ext_names,
            offsets: ext_offsets,
            values: ext_values,
        },
        unlisted_extensions,
    })
}

/// Loads `cache_path` ONLY when its header freshness stamp matches `db_path` (size, mtime,
/// SQLite `file_change_counter`, and clean WAL). Returns `None` if missing, corrupt, or stale.
pub fn load_compact_cache_if_fresh(
    cache_path: &Path,
    db_path: &Path,
) -> Option<CompactSearchIndex> {
    if !is_compact_cache_fresh_for_db(cache_path, db_path) {
        return None;
    }
    load_compact_cache(cache_path)
}

struct StreamReader<R> {
    inner: R,
    remaining: usize,
    hasher: FastHasher64,
}

impl<R: Read> StreamReader<R> {
    fn new(inner: R, payload_len: usize) -> Self {
        Self {
            inner,
            remaining: payload_len,
            hasher: FastHasher64::new(),
        }
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.remaining
    }

    #[inline]
    fn finish_checksum(self) -> u64 {
        self.hasher.finish()
    }

    #[inline]
    fn read_exact_buf(&mut self, buf: &mut [u8]) -> Option<()> {
        if buf.len() > self.remaining {
            return None;
        }
        self.inner.read_exact(buf).ok()?;
        self.remaining -= buf.len();
        self.hasher.update(buf);
        Some(())
    }

    #[inline]
    fn read_u8(&mut self) -> Option<u8> {
        let mut b = [0u8; 1];
        self.read_exact_buf(&mut b)?;
        Some(b[0])
    }

    #[inline]
    fn read_u16(&mut self) -> Option<u16> {
        let mut b = [0u8; 2];
        self.read_exact_buf(&mut b)?;
        Some(u16::from_le_bytes(b))
    }

    #[inline]
    fn read_u32(&mut self) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read_exact_buf(&mut b)?;
        Some(u32::from_le_bytes(b))
    }

    #[inline]
    fn read_u64(&mut self) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read_exact_buf(&mut b)?;
        Some(u64::from_le_bytes(b))
    }

    #[inline]
    fn read_i64(&mut self) -> Option<i64> {
        let mut b = [0u8; 8];
        self.read_exact_buf(&mut b)?;
        Some(i64::from_le_bytes(b))
    }

    fn read_byte_vec(&mut self, len: usize) -> Option<Vec<u8>> {
        if len > self.remaining {
            return None;
        }
        let mut out: Vec<u8> = Vec::with_capacity(len);
        if len == 0 {
            return Some(out);
        }
        // SAFETY: `out` has capacity `len`; we initialize all `len` bytes via `read_exact`
        // before returning `out`. If `read_exact` fails, `out` is dropped while its len is still 0.
        let raw_slice = unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr(), len) };
        self.read_exact_buf(raw_slice)?;
        // SAFETY: `read_exact_buf` initialized all `len` bytes.
        unsafe {
            out.set_len(len);
        }
        Some(out)
    }

    fn read_records_vec(&mut self) -> Option<Vec<CompactRecord>> {
        let len = self.read_u32()? as usize;
        let byte_len = len.checked_mul(K_RECORD_WIRE_BYTES)?;
        if byte_len > self.remaining {
            return None;
        }
        let mut out: Vec<CompactRecord> = Vec::with_capacity(len);
        if len == 0 {
            return Some(out);
        }
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `CompactRecord` is `#[repr(C)]`, 72 bytes, zero padding, all integer fields,
            // target is little-endian, `out` has capacity `len`, and `read_exact_buf` fills all
            // `byte_len` bytes before `set_len(len)` is called.
            let raw_slice =
                unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), byte_len) };
            self.read_exact_buf(raw_slice)?;
            // SAFETY: Every byte of `out[..len]` was initialized by `read_exact_buf`.
            unsafe {
                out.set_len(len);
            }
            Some(out)
        }
        #[cfg(not(target_endian = "little"))]
        {
            for _ in 0..len {
                out.push(CompactRecord {
                    volume_idx: self.read_u16()?,
                    ext_id: self.read_u16()?,
                    name_len: self.read_u16()?,
                    flags: self.read_u16()?,
                    name_offset: self.read_u32()?,
                    parent_idx: self.read_u32()?,
                    frn_low: self.read_u64()?,
                    frn_high: self.read_u64()?,
                    size_bytes: self.read_u64()?,
                    allocated_size_bytes: self.read_u64()?,
                    modified_time: self.read_u64()?,
                    created_time: self.read_u64()?,
                    char_mask: self.read_u64()?,
                });
            }
            Some(out)
        }
    }

    fn read_u32_vec(&mut self) -> Option<Vec<u32>> {
        let len = self.read_u32()? as usize;
        let byte_len = len.checked_mul(4)?;
        if byte_len > self.remaining {
            return None;
        }
        let mut out: Vec<u32> = Vec::with_capacity(len);
        if len == 0 {
            return Some(out);
        }
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `u32` is POD little-endian, `out` has capacity `len`, and `read_exact_buf`
            // fills all `byte_len` bytes before `set_len(len)`.
            let raw_slice =
                unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), byte_len) };
            self.read_exact_buf(raw_slice)?;
            // SAFETY: Every byte of `out[..len]` was initialized by `read_exact_buf`.
            unsafe {
                out.set_len(len);
            }
            Some(out)
        }
        #[cfg(not(target_endian = "little"))]
        {
            for _ in 0..len {
                out.push(self.read_u32()?);
            }
            Some(out)
        }
    }

    fn read_u64_vec(&mut self) -> Option<Vec<u64>> {
        let len = self.read_u32()? as usize;
        let byte_len = len.checked_mul(8)?;
        if byte_len > self.remaining {
            return None;
        }
        let mut out: Vec<u64> = Vec::with_capacity(len);
        if len == 0 {
            return Some(out);
        }
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `u64` is POD little-endian, `out` has capacity `len`, and `read_exact_buf`
            // fills all `byte_len` bytes before `set_len(len)`.
            let raw_slice =
                unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), byte_len) };
            self.read_exact_buf(raw_slice)?;
            // SAFETY: Every byte of `out[..len]` was initialized by `read_exact_buf`.
            unsafe {
                out.set_len(len);
            }
            Some(out)
        }
        #[cfg(not(target_endian = "little"))]
        {
            for _ in 0..len {
                out.push(self.read_u64()?);
            }
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry_record::EntryRecord;
    use crate::projection::Projection;
    use tempfile::TempDir;

    #[test]
    fn swar_ascii_fold_matches_scalar_for_all_bytes_and_alignments() {
        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        for offset in 0..8 {
            let slice = &all_bytes[offset..];
            let actual = fold_ascii_bytes_swar(slice);
            let expected: Vec<u8> = slice
                .iter()
                .map(|&b| if b.is_ascii_uppercase() { b + 0x20 } else { b })
                .collect();
            assert_eq!(actual, expected, "mismatch at offset {offset}");
        }
    }

    #[test]
    fn streaming_hasher_matches_oneshot_across_arbitrary_chunks() {
        let data: Vec<u8> = (0..1031usize)
            .map(|i| ((i * 131 + 17) & 0xFF) as u8)
            .collect();
        let oneshot = fast_checksum_64_v3(&data);
        for &chunk_size in &[1usize, 3, 7, 13, 31, 32, 33, 64, 100, 1031] {
            let mut h = FastHasher64::new();
            for chunk in data.chunks(chunk_size) {
                h.update(chunk);
            }
            assert_eq!(h.finish(), oneshot, "chunk_size={chunk_size}");
        }
    }

    #[test]
    fn compact_cache_round_trip_overwrite_and_corruption_rejection() {
        let tmp = TempDir::new().expect("tempdir");
        let cache_path = tmp.path().join("fastfiles.ffidx");

        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        let key = VolumeKey::new([3u8; 16], 99);
        proj.upsert(
            vol,
            &EntryRecord {
                id: crate::identity::FileId::from_ntfs(5),
                parent_id: crate::identity::FileId::from_ntfs(5),
                name: "C:".encode_utf16().collect(),
                attributes: 0x10,
                ..Default::default()
            },
        );
        proj.upsert(
            vol,
            &EntryRecord {
                id: crate::identity::FileId::from_ntfs(10),
                parent_id: crate::identity::FileId::from_ntfs(5),
                name: "FastFiles_Café.EXE".encode_utf16().collect(),
                size_bytes: 4_000_000,
                allocated_size_bytes: 4_001_792,
                allocated_size_known: true,
                attributes: 0x20,
                ..Default::default()
            },
        );

        let idx = CompactSearchIndex::build_from_projection(
            &proj,
            &[(vol, key, "C:".to_owned(), true)],
            232_000_000,
            1,
        );
        save_compact_cache(&cache_path, &idx).expect("save cache");
        // Second save verifies atomic MoveFileExW replace over an existing file.
        save_compact_cache(&cache_path, &idx).expect("overwrite cache");

        let loaded = load_compact_cache(&cache_path).expect("load cache");
        assert_eq!(loaded.record_count(), 2);
        assert_eq!(loaded.source_db_size, 232_000_000);
        assert_eq!(loaded.records, idx.records);
        assert_eq!(loaded.names_utf8, idx.names_utf8);
        assert_eq!(loaded.names_folded, idx.names_folded);
        assert_eq!(loaded.subtree_end, idx.subtree_end);
        assert_eq!(loaded.child_offsets, idx.child_offsets);
        assert_eq!(loaded.child_values, idx.child_values);
        assert_eq!(loaded.trigrams.keys, idx.trigrams.keys);
        assert_eq!(loaded.extensions.ext_names, idx.extensions.ext_names);

        // Flip 1 byte in payload -> checksum must reject cleanly.
        let mut raw = fs::read(&cache_path).expect("read raw");
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        fs::write(&cache_path, &raw).expect("write corrupted");
        assert!(load_compact_cache(&cache_path).is_none());

        // Truncated file -> must reject cleanly.
        raw.truncate(raw.len() - 16);
        fs::write(&cache_path, &raw).expect("write truncated");
        assert!(load_compact_cache(&cache_path).is_none());

        // Old v2 and unproven v3 magics -> must reject cleanly.
        let mut old_magic = vec![0u8; 128];
        old_magic[0..8].copy_from_slice(b"FFIDX002");
        fs::write(&cache_path, &old_magic).expect("write v2");
        assert!(load_compact_cache(&cache_path).is_none());

        old_magic[0..8].copy_from_slice(b"FFIDX003");
        old_magic[8..12].copy_from_slice(&3u32.to_le_bytes());
        fs::write(&cache_path, &old_magic).expect("write v3");
        assert!(load_compact_cache(&cache_path).is_none());
        assert!(read_compact_cache_header(&cache_path).is_none());
    }

    #[test]
    fn same_count_in_place_edit_changes_store_freshness_digest() {
        let tmp = TempDir::new().expect("tempdir");
        let db_path = tmp.path().join("same_count.db");
        let mut store = crate::store::Store::new();
        assert!(store.open(&db_path.to_string_lossy()).opened);
        let (vol_id, _) = store
            .get_or_create_volume(&VolumeKey::new([0x12; 16], 42))
            .expect("vol");
        let initial = vec![
            crate::entry_record::EntryChange::upsert(EntryRecord {
                id: crate::identity::FileId::from_ntfs(5),
                parent_id: crate::identity::FileId::from_ntfs(5),
                name: "C:".encode_utf16().collect(),
                attributes: 0x10,
                ..Default::default()
            }),
            crate::entry_record::EntryChange::upsert(EntryRecord {
                id: crate::identity::FileId::from_ntfs(10),
                parent_id: crate::identity::FileId::from_ntfs(5),
                name: "alpha_file.txt".encode_utf16().collect(),
                size_bytes: 100,
                attributes: 0x20,
                ..Default::default()
            }),
        ];
        assert!(store.apply_batch(vol_id, &initial));
        let digest_before = store.compute_compact_freshness_digest();
        let seq_before = store.compact_mutation_seq();

        // Same-count in-place rename (same FRN, same term_rowid, same entry count).
        let rename = vec![crate::entry_record::EntryChange::upsert(EntryRecord {
            id: crate::identity::FileId::from_ntfs(10),
            parent_id: crate::identity::FileId::from_ntfs(5),
            name: "omega_file.txt".encode_utf16().collect(),
            size_bytes: 100,
            attributes: 0x20,
            ..Default::default()
        })];
        assert!(store.apply_batch(vol_id, &rename));
        let digest_after = store.compute_compact_freshness_digest();
        let seq_after = store.compact_mutation_seq();

        assert!(seq_after > seq_before);
        assert_ne!(
            digest_before, digest_after,
            "same-count in-place rename must change compact freshness digest"
        );
        store.close(true);
    }
}
