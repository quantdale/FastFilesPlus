//! Pure-Rust parser for untrusted NTFS USN journal records (`USN_RECORD_V2`
//! and `USN_RECORD_V3`) and IOCTL record buffers.

/// Minimum fixed byte size of `USN_RECORD_V2` before `FileName`.
pub const USN_RECORD_V2_MIN_SIZE: usize = 60;

/// Minimum fixed byte size of `USN_RECORD_V3` before `FileName`.
pub const USN_RECORD_V3_MIN_SIZE: usize = 76;

/// Size of `USN_RECORD_COMMON_HEADER` (`RecordLength: u32`, `MajorVersion: u16`, `MinorVersion: u16`).
pub const USN_COMMON_HEADER_SIZE: usize = 8;

/// Maximum valid NTFS filename length in UTF-16 code units.
pub const MAX_USN_FILE_NAME_CHARS: usize = 255;

/// Decoded `USN_RECORD_V2` or `USN_RECORD_V3`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecodedUsnRecord {
    /// Total declared `RecordLength` in bytes.
    pub record_length: u32,
    /// `MajorVersion` (`2` or `3`).
    pub major_version: u16,
    /// `MinorVersion`.
    pub minor_version: u16,
    /// Journal Update Sequence Number.
    pub usn: u64,
    /// 64-bit NTFS File Reference Number (high 64 bits verified `0` for V3).
    pub file_reference_number: u64,
    /// 64-bit NTFS parent directory FRN (high 64 bits verified `0` for V3).
    pub parent_file_reference_number: u64,
    /// `USN_REASON_*` bitmask.
    pub reason: u32,
    /// `SourceInfo` bitmask.
    pub source_info: u32,
    /// `SecurityId`.
    pub security_id: u32,
    /// Windows FILETIME timestamp.
    pub timestamp: u64,
    /// Win32 file attributes.
    pub file_attributes: u32,
    /// Declared `FileNameLength` in bytes (even, `<= 510`).
    pub file_name_length: u16,
    /// Declared `FileNameOffset` in bytes from the start of this record.
    pub file_name_offset: u16,
    /// Decoded UTF-16 code units of the filename.
    pub file_name: Vec<u16>,
}

/// Zero-allocation borrowed view of a validated `USN_RECORD_V2` or `USN_RECORD_V3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnRecordView<'a> {
    /// Total declared `RecordLength` in bytes.
    pub record_length: u32,
    /// `MajorVersion` (`2` or `3`).
    pub major_version: u16,
    /// `MinorVersion`.
    pub minor_version: u16,
    /// Journal Update Sequence Number.
    pub usn: u64,
    /// 64-bit NTFS File Reference Number (high 64 bits verified `0` for V3).
    pub file_reference_number: u64,
    /// 64-bit NTFS parent directory FRN (high 64 bits verified `0` for V3).
    pub parent_file_reference_number: u64,
    /// `USN_REASON_*` bitmask.
    pub reason: u32,
    /// `SourceInfo` bitmask.
    pub source_info: u32,
    /// `SecurityId`.
    pub security_id: u32,
    /// Windows FILETIME timestamp.
    pub timestamp: u64,
    /// Win32 file attributes.
    pub file_attributes: u32,
    /// Declared `FileNameLength` in bytes (even, `<= 510`).
    pub file_name_length: u16,
    /// Declared `FileNameOffset` in bytes from the start of this record.
    pub file_name_offset: u16,
    /// Validated even-length (`<= 510` bytes) little-endian UTF-16 filename slice.
    pub file_name_bytes: &'a [u8],
}

/// Clears `out` and decodes little-endian UTF-16 code units from `name_bytes`.
#[inline]
pub fn decode_usn_file_name_into(name_bytes: &[u8], out: &mut Vec<u16>) {
    out.clear();
    let units = name_bytes.len() / 2;
    out.reserve(units);
    out.extend(
        name_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair)),
    );
}

impl UsnRecordView<'_> {
    /// Clears `out` and decodes [`Self::file_name_bytes`] into little-endian UTF-16 code units.
    #[inline]
    pub fn decode_file_name_into(&self, out: &mut Vec<u16>) {
        decode_usn_file_name_into(self.file_name_bytes, out);
    }

    /// Materializes an owned [`DecodedUsnRecord`] from this borrowed view.
    #[inline]
    #[must_use]
    pub fn to_owned_record(&self) -> DecodedUsnRecord {
        let mut file_name = Vec::with_capacity(self.file_name_bytes.len() / 2);
        self.decode_file_name_into(&mut file_name);
        DecodedUsnRecord {
            record_length: self.record_length,
            major_version: self.major_version,
            minor_version: self.minor_version,
            usn: self.usn,
            file_reference_number: self.file_reference_number,
            parent_file_reference_number: self.parent_file_reference_number,
            reason: self.reason,
            source_info: self.source_info,
            security_id: self.security_id,
            timestamp: self.timestamp,
            file_attributes: self.file_attributes,
            file_name_length: self.file_name_length,
            file_name_offset: self.file_name_offset,
            file_name,
        }
    }
}

/// Decoded output buffer from `FSCTL_READ_USN_JOURNAL` or `FSCTL_ENUM_USN_DATA`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecodedUsnBuffer {
    /// Leading 8-byte opaque cursor / next USN from the IOCTL output buffer.
    pub next_usn: u64,
    /// All decoded USN records in buffer order.
    pub records: Vec<DecodedUsnRecord>,
}

#[inline(always)]
fn le_u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

#[inline(always)]
fn le_u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[inline(always)]
fn le_u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

#[inline(always)]
fn validate_filename_range(
    filename_offset: u16,
    filename_length: u16,
    record_length: usize,
    minimum_filename_offset: usize,
) -> Option<(usize, usize)> {
    let off = usize::from(filename_offset);
    let len = usize::from(filename_length);
    if off < minimum_filename_offset || !len.is_multiple_of(2) || len > MAX_USN_FILE_NAME_CHARS * 2
    {
        return None;
    }
    let end = off.checked_add(len)?;
    if end > record_length {
        return None;
    }
    Some((off, end))
}

/// Decodes one complete `USN_RECORD_V2` or `USN_RECORD_V3` into a zero-allocation
/// [`UsnRecordView`] borrowing `record_bytes`.
///
/// The supplied byte slice is treated as untrusted: `RecordLength`, minimum
/// version-specific prefix size (`60` for V2, `76` for V3), zero high 64 bits
/// on V3 `FILE_ID_128` FRNs, and filename bounds (`<= 255` UTF-16 chars, even
/// byte length, within `RecordLength`) are validated before any data is read.
#[inline]
pub fn decode_usn_record_view(record_bytes: &[u8]) -> Option<UsnRecordView<'_>> {
    let common = record_bytes.first_chunk::<USN_COMMON_HEADER_SIZE>()?;

    let declared_record_length_u32 = le_u32_at(common, 0);
    let declared_record_length = usize::try_from(declared_record_length_u32).ok()?;
    let rec = record_bytes.get(..declared_record_length)?;

    let major_version = le_u16_at(common, 4);
    let minor_version = le_u16_at(common, 6);

    let (
        min_filename_offset,
        file_reference_number,
        parent_file_reference_number,
        usn,
        timestamp,
        reason,
        source_info,
        security_id,
        file_attributes,
        file_name_length,
        file_name_offset,
    ) = match major_version {
        2 => {
            let hdr = rec.first_chunk::<USN_RECORD_V2_MIN_SIZE>()?;
            (
                USN_RECORD_V2_MIN_SIZE,
                le_u64_at(hdr, 8),
                le_u64_at(hdr, 16),
                le_u64_at(hdr, 24),
                le_u64_at(hdr, 32),
                le_u32_at(hdr, 40),
                le_u32_at(hdr, 44),
                le_u32_at(hdr, 48),
                le_u32_at(hdr, 52),
                le_u16_at(hdr, 56),
                le_u16_at(hdr, 58),
            )
        }
        3 => {
            let hdr = rec.first_chunk::<USN_RECORD_V3_MIN_SIZE>()?;
            let frn_low = le_u64_at(hdr, 8);
            let frn_high = le_u64_at(hdr, 16);
            let parent_low = le_u64_at(hdr, 24);
            let parent_high = le_u64_at(hdr, 32);
            if (frn_high | parent_high) != 0 {
                return None;
            }
            (
                USN_RECORD_V3_MIN_SIZE,
                frn_low,
                parent_low,
                le_u64_at(hdr, 40),
                le_u64_at(hdr, 48),
                le_u32_at(hdr, 56),
                le_u32_at(hdr, 60),
                le_u32_at(hdr, 64),
                le_u32_at(hdr, 68),
                le_u16_at(hdr, 72),
                le_u16_at(hdr, 74),
            )
        }
        _ => return None,
    };

    let (name_start, name_end) = validate_filename_range(
        file_name_offset,
        file_name_length,
        declared_record_length,
        min_filename_offset,
    )?;
    let file_name_bytes = rec.get(name_start..name_end)?;

    Some(UsnRecordView {
        record_length: declared_record_length_u32,
        major_version,
        minor_version,
        usn,
        file_reference_number,
        parent_file_reference_number,
        reason,
        source_info,
        security_id,
        timestamp,
        file_attributes,
        file_name_length,
        file_name_offset,
        file_name_bytes,
    })
}

/// Visits every validated `USN_RECORD_V2` / `USN_RECORD_V3` in a full USN IOCTL
/// output buffer (`[8-byte next_usn] [records...]`) with zero heap allocations.
///
/// Returns `Some(next_usn)` if the entire buffer is valid, or `None` on
/// truncated headers (`< 8` bytes), malformed/unsupported records, or trailing
/// garbage bytes.
#[inline]
pub fn for_each_usn_record_view<F: FnMut(UsnRecordView<'_>)>(
    buffer: &[u8],
    mut f: F,
) -> Option<u64> {
    let next_usn_bytes = buffer.first_chunk::<8>()?;
    let next_usn = u64::from_le_bytes(*next_usn_bytes);
    let mut rest = &buffer[8..];

    while !rest.is_empty() {
        let view = decode_usn_record_view(rest)?;
        let step = usize::try_from(view.record_length).ok()?;
        rest = rest.get(step..)?;
        f(view);
    }

    Some(next_usn)
}

/// Decodes one complete `USN_RECORD_V2` or `USN_RECORD_V3` from `record_bytes`.
///
/// Implemented directly on top of [`decode_usn_record_view`] so validation has
/// a single source of truth.
pub fn decode_usn_record(record_bytes: &[u8]) -> Option<DecodedUsnRecord> {
    decode_usn_record_view(record_bytes).map(|view| view.to_owned_record())
}

/// Decodes a full USN IOCTL output buffer (`[8-byte next_usn] [records...]`).
///
/// Rejects truncated headers (`< 8` bytes), malformed or unsupported records,
/// and any trailing garbage bytes that do not form a complete valid record.
pub fn decode_usn_buffer(buffer: &[u8]) -> Option<DecodedUsnBuffer> {
    if buffer.len() < 8 {
        return None;
    }
    let mut records = Vec::with_capacity((buffer.len() - 8) / 80);
    let next_usn = for_each_usn_record_view(buffer, |view| {
        records.push(view.to_owned_record());
    })?;
    Some(DecodedUsnBuffer { next_usn, records })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u16_le(buf: &mut [u8], offset: usize, val: u16) {
        buf[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u32_le(buf: &mut [u8], offset: usize, val: u32) {
        buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u64_le(buf: &mut [u8], offset: usize, val: u64) {
        buf[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
    }

    #[allow(clippy::too_many_arguments)]
    fn build_v2_record(
        frn: u64,
        parent_frn: u64,
        usn: u64,
        timestamp: u64,
        reason: u32,
        attrs: u32,
        name: &[u16],
        align_to_8: bool,
    ) -> Vec<u8> {
        let name_bytes = name.len() * 2;
        let raw_len = USN_RECORD_V2_MIN_SIZE + name_bytes;
        let rec_len = if align_to_8 {
            (raw_len + 7) & !7
        } else {
            raw_len
        };
        let mut buf = vec![0u8; rec_len];
        write_u32_le(&mut buf, 0, rec_len as u32);
        write_u16_le(&mut buf, 4, 2);
        write_u16_le(&mut buf, 6, 0);
        write_u64_le(&mut buf, 8, frn);
        write_u64_le(&mut buf, 16, parent_frn);
        write_u64_le(&mut buf, 24, usn);
        write_u64_le(&mut buf, 32, timestamp);
        write_u32_le(&mut buf, 40, reason);
        write_u32_le(&mut buf, 44, 0);
        write_u32_le(&mut buf, 48, 0);
        write_u32_le(&mut buf, 52, attrs);
        write_u16_le(&mut buf, 56, name_bytes as u16);
        write_u16_le(&mut buf, 58, USN_RECORD_V2_MIN_SIZE as u16);
        for (i, ch) in name.iter().enumerate() {
            write_u16_le(&mut buf, USN_RECORD_V2_MIN_SIZE + i * 2, *ch);
        }
        buf
    }

    #[allow(clippy::too_many_arguments)]
    fn build_v3_record(
        frn_low: u64,
        frn_high: u64,
        parent_low: u64,
        parent_high: u64,
        usn: u64,
        timestamp: u64,
        reason: u32,
        attrs: u32,
        name: &[u16],
        align_to_8: bool,
    ) -> Vec<u8> {
        let name_bytes = name.len() * 2;
        let raw_len = USN_RECORD_V3_MIN_SIZE + name_bytes;
        let rec_len = if align_to_8 {
            (raw_len + 7) & !7
        } else {
            raw_len
        };
        let mut buf = vec![0u8; rec_len];
        write_u32_le(&mut buf, 0, rec_len as u32);
        write_u16_le(&mut buf, 4, 3);
        write_u16_le(&mut buf, 6, 0);
        write_u64_le(&mut buf, 8, frn_low);
        write_u64_le(&mut buf, 16, frn_high);
        write_u64_le(&mut buf, 24, parent_low);
        write_u64_le(&mut buf, 32, parent_high);
        write_u64_le(&mut buf, 40, usn);
        write_u64_le(&mut buf, 48, timestamp);
        write_u32_le(&mut buf, 56, reason);
        write_u32_le(&mut buf, 60, 0);
        write_u32_le(&mut buf, 64, 0);
        write_u32_le(&mut buf, 68, attrs);
        write_u16_le(&mut buf, 72, name_bytes as u16);
        write_u16_le(&mut buf, 74, USN_RECORD_V3_MIN_SIZE as u16);
        for (i, ch) in name.iter().enumerate() {
            write_u16_le(&mut buf, USN_RECORD_V3_MIN_SIZE + i * 2, *ch);
        }
        buf
    }

    #[test]
    fn decodes_valid_v2_and_v3_records() {
        let name: Vec<u16> = "delta.log".encode_utf16().collect();
        let name_bytes = (name.len() * 2) as u16;

        let v2_buf = build_v2_record(
            0x0001_0000_0000_0042,
            5,
            987_654,
            1_337_000_000,
            0x0000_0002,
            0x20,
            &name,
            false,
        );
        let decoded_v2 = decode_usn_record(&v2_buf).expect("valid v2");
        assert_eq!(decoded_v2.major_version, 2);
        assert_eq!(decoded_v2.usn, 987_654);
        assert_eq!(decoded_v2.file_reference_number, 0x0001_0000_0000_0042);
        assert_eq!(decoded_v2.parent_file_reference_number, 5);
        assert_eq!(decoded_v2.file_name_length, name_bytes);
        assert_eq!(decoded_v2.file_name_offset, USN_RECORD_V2_MIN_SIZE as u16);
        assert_eq!(decoded_v2.file_name, name);

        let v3_buf = build_v3_record(
            0x0002_0000_0000_0099,
            0,
            5,
            0,
            112_233,
            1_338_000_000,
            0x0000_0100,
            0x20,
            &name,
            false,
        );
        let decoded_v3 = decode_usn_record(&v3_buf).expect("valid v3");
        assert_eq!(decoded_v3.major_version, 3);
        assert_eq!(decoded_v3.file_reference_number, 0x0002_0000_0000_0099);
        assert_eq!(decoded_v3.parent_file_reference_number, 5);
        assert_eq!(decoded_v3.usn, 112_233);
        assert_eq!(decoded_v3.file_name, name);
    }

    #[test]
    fn rejects_non_zero_high_file_id_unsupported_versions_and_bad_bounds() {
        let name: Vec<u16> = "ab".encode_utf16().collect();

        // V3 with non-zero high 64 bits in FRN.
        let bad_frn_high = build_v3_record(1, 1, 5, 0, 10, 0, 0, 0, &name, false);
        assert!(decode_usn_record(&bad_frn_high).is_none());

        // V3 with non-zero high 64 bits in parent FRN.
        let bad_parent_high = build_v3_record(1, 0, 5, 1, 10, 0, 0, 0, &name, false);
        assert!(decode_usn_record(&bad_parent_high).is_none());

        // Unsupported major version (V4).
        let mut v4_buf = build_v3_record(1, 0, 5, 0, 10, 0, 0, 0, &name, false);
        write_u16_le(&mut v4_buf, 4, 4);
        assert!(decode_usn_record(&v4_buf).is_none());

        // Odd UTF-16 byte length.
        let mut bad_v2 = build_v2_record(1, 5, 10, 0, 0, 0, &utf16_str("abc"), false);
        write_u16_le(&mut bad_v2, 56, 3);
        assert!(decode_usn_record(&bad_v2).is_none());

        // FileNameOffset overlapping fixed header.
        let mut bad_off = build_v2_record(1, 5, 10, 0, 0, 0, &name, false);
        write_u16_le(&mut bad_off, 58, (USN_RECORD_V2_MIN_SIZE - 2) as u16);
        assert!(decode_usn_record(&bad_off).is_none());

        // FileNameOffset + FileNameLength past RecordLength.
        let mut bad_range = build_v2_record(1, 5, 10, 0, 0, 0, &name, false);
        write_u16_le(&mut bad_range, 58, (USN_RECORD_V2_MIN_SIZE + 2) as u16);
        assert!(decode_usn_record(&bad_range).is_none());

        // RecordLength exceeding slice size.
        let mut bad_rec_len = build_v2_record(1, 5, 10, 0, 0, 0, &name, false);
        let len = bad_rec_len.len() as u32;
        write_u32_le(&mut bad_rec_len, 0, len + 8);
        assert!(decode_usn_record(&bad_rec_len).is_none());

        // RecordLength smaller than version minimum.
        let mut too_short_v2 = build_v2_record(1, 5, 10, 0, 0, 0, &[], false);
        write_u32_le(&mut too_short_v2, 0, 56);
        assert!(decode_usn_record(&too_short_v2).is_none());

        let mut too_short_v3 = build_v3_record(1, 0, 5, 0, 10, 0, 0, 0, &[], false);
        write_u32_le(&mut too_short_v3, 0, 72);
        assert!(decode_usn_record(&too_short_v3).is_none());

        // Filename > 255 UTF-16 chars (256 chars = 512 bytes) rejected.
        let long_name = vec![b'a' as u16; 256];
        let too_long_name_rec = build_v2_record(1, 5, 10, 0, 0, 0, &long_name, false);
        assert!(decode_usn_record(&too_long_name_rec).is_none());

        // Exactly 255 UTF-16 chars accepted.
        let max_name = vec![b'a' as u16; 255];
        let max_name_rec = build_v2_record(1, 5, 10, 0, 0, 0, &max_name, false);
        assert_eq!(
            decode_usn_record(&max_name_rec)
                .expect("255 chars valid")
                .file_name
                .len(),
            255
        );

        // Short buffers.
        assert!(decode_usn_record(&[]).is_none());
        assert!(decode_usn_record(&[0u8; 4]).is_none());
    }

    fn utf16_str(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn decode_usn_buffer_parses_multiple_records_and_rejects_trailing_garbage() {
        let r1 = build_v2_record(10, 5, 100, 1, 1, 0x20, &utf16_str("delta.log"), true);
        let r2 = build_v3_record(20, 0, 5, 0, 200, 2, 2, 0x10, &utf16_str("dir"), true);

        let mut buf = Vec::new();
        buf.extend_from_slice(&300u64.to_le_bytes());
        buf.extend_from_slice(&r1);
        buf.extend_from_slice(&r2);

        let decoded = decode_usn_buffer(&buf).expect("valid multi-record buffer");
        assert_eq!(decoded.next_usn, 300);
        assert_eq!(decoded.records.len(), 2);
        assert_eq!(decoded.records[0].file_name, utf16_str("delta.log"));
        assert_eq!(decoded.records[1].file_name, utf16_str("dir"));

        // Empty records buffer with valid 8-byte next_usn header.
        let empty_records = decode_usn_buffer(&42u64.to_le_bytes()).expect("empty buffer");
        assert_eq!(empty_records.next_usn, 42);
        assert!(empty_records.records.is_empty());

        // Trailing garbage (< 8 bytes).
        let mut trailing_short = buf.clone();
        trailing_short.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        assert!(decode_usn_buffer(&trailing_short).is_none());

        // Trailing garbage (>= 8 bytes with invalid record header).
        let mut trailing_bad_rec = buf.clone();
        trailing_bad_rec.extend_from_slice(&[0u8; 16]);
        assert!(decode_usn_buffer(&trailing_bad_rec).is_none());

        // Truncated buffer header (< 8 bytes).
        assert!(decode_usn_buffer(&[0u8; 7]).is_none());
    }

    #[test]
    fn zero_alloc_view_and_for_each_match_owned_decode() {
        let r1 = build_v2_record(
            10,
            5,
            100,
            1,
            0x0000_0100,
            0x20,
            &utf16_str("longer_name.log"),
            true,
        );
        let r2 = build_v3_record(
            20,
            0,
            5,
            0,
            200,
            2,
            0x0000_0200,
            0x10,
            &utf16_str("d"),
            true,
        );

        let mut buf = Vec::new();
        buf.extend_from_slice(&777u64.to_le_bytes());
        buf.extend_from_slice(&r1);
        buf.extend_from_slice(&r2);

        let owned = decode_usn_buffer(&buf).expect("valid owned buffer");
        let mut scratch = Vec::new();
        let mut seen = Vec::new();
        let next_usn = for_each_usn_record_view(&buf, |view| {
            view.decode_file_name_into(&mut scratch);
            seen.push((
                view.major_version,
                view.usn,
                view.file_reference_number,
                view.parent_file_reference_number,
                view.reason,
                view.file_attributes,
                view.file_name_bytes.len(),
                scratch.clone(),
            ));
        })
        .expect("valid view buffer");

        assert_eq!(next_usn, owned.next_usn);
        assert_eq!(seen.len(), owned.records.len());
        for (i, rec) in owned.records.iter().enumerate() {
            assert_eq!(seen[i].0, rec.major_version);
            assert_eq!(seen[i].1, rec.usn);
            assert_eq!(seen[i].2, rec.file_reference_number);
            assert_eq!(seen[i].3, rec.parent_file_reference_number);
            assert_eq!(seen[i].4, rec.reason);
            assert_eq!(seen[i].5, rec.file_attributes);
            assert_eq!(seen[i].6, rec.file_name.len() * 2);
            assert_eq!(seen[i].7, rec.file_name);
        }

        // Rejects truncated header and trailing garbage identically.
        assert!(for_each_usn_record_view(&[0u8; 7], |_| {}).is_none());
        let mut bad_tail = buf.clone();
        bad_tail.extend_from_slice(&[1, 2, 3, 4]);
        assert!(for_each_usn_record_view(&bad_tail, |_| {}).is_none());

        // Single-record view check on 255-char max and 256-char reject.
        let max_rec = build_v2_record(1, 5, 10, 0, 0, 0, &vec![b'z' as u16; 255], false);
        let view = decode_usn_record_view(&max_rec).expect("255 chars valid");
        assert_eq!(view.file_name_bytes.len(), 510);
        let over_rec = build_v2_record(1, 5, 10, 0, 0, 0, &vec![b'z' as u16; 256], false);
        assert!(decode_usn_record_view(&over_rec).is_none());
    }
}
