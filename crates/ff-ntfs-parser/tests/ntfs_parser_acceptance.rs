//! Black-box acceptance and regression tests for `ff-ntfs-parser`.

use ff_ntfs_parser::mft::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_RECORD_DIRECTORY_FLAG, FILE_RECORD_IN_USE_FLAG, FixupResult,
    MAX_MFT_DATA_RUN_EXTENTS, MftExtent, MftSource, UPDATE_SEQUENCE_STRIDE,
    apply_fixup_and_validate, parse_mft_attributes, parse_mft_data_runs, parse_mft_file,
};
use ff_ntfs_parser::usn::{
    MAX_USN_FILE_NAME_CHARS, USN_RECORD_V2_MIN_SIZE, USN_RECORD_V3_MIN_SIZE, decode_usn_buffer,
    decode_usn_record,
};

fn write_u16_le(buf: &mut [u8], offset: usize, val: u16) {
    buf[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32_le(buf: &mut [u8], offset: usize, val: u32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], offset: usize, val: u64) {
    buf[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

struct SyntheticMftBuilder {
    buf: Vec<u8>,
    write_pos: usize,
}

impl SyntheticMftBuilder {
    fn new(record_size: usize, flags: u16) -> Self {
        let mut buf = vec![0u8; record_size];
        let write_pos = 56usize;
        buf[0..4].copy_from_slice(b"FILE");
        write_u16_le(&mut buf, 4, 48); // USA offset
        write_u16_le(
            &mut buf,
            6,
            (record_size / UPDATE_SEQUENCE_STRIDE + 1) as u16,
        );
        write_u16_le(&mut buf, 20, write_pos as u16); // first attribute offset
        write_u16_le(&mut buf, 22, flags);
        Self { buf, write_pos }
    }

    fn set_base_file_record_segment(&mut self, base_ref: u64) {
        write_u64_le(&mut self.buf, 32, base_ref);
    }

    fn add_standard_info(&mut self, created: u64, modified: u64, accessed: u64, attrs: u32) {
        const VALUE_LEN: u32 = 48;
        const VALUE_OFF: u16 = 24;
        const REC_LEN: u32 = (VALUE_OFF as u32) + VALUE_LEN;
        let p = self.write_pos;
        write_u32_le(&mut self.buf, p, 0x10);
        write_u32_le(&mut self.buf, p + 4, REC_LEN);
        self.buf[p + 8] = 0; // resident
        write_u32_le(&mut self.buf, p + 16, VALUE_LEN);
        write_u16_le(&mut self.buf, p + 20, VALUE_OFF);
        let v = p + usize::from(VALUE_OFF);
        write_u64_le(&mut self.buf, v, created);
        write_u64_le(&mut self.buf, v + 8, modified);
        write_u64_le(&mut self.buf, v + 24, accessed);
        write_u32_le(&mut self.buf, v + 32, attrs);
        self.write_pos += REC_LEN as usize;
    }

    fn add_file_name(
        &mut self,
        parent_ref: u64,
        alloc_size: u64,
        real_size: u64,
        ns_type: u8,
        name: &[u16],
    ) {
        let value_len = (66 + name.len() * 2) as u32;
        const VALUE_OFF: u16 = 24;
        let rec_len = (u32::from(VALUE_OFF) + value_len + 7) & !7;
        let p = self.write_pos;
        write_u32_le(&mut self.buf, p, 0x30);
        write_u32_le(&mut self.buf, p + 4, rec_len);
        self.buf[p + 8] = 0;
        write_u32_le(&mut self.buf, p + 16, value_len);
        write_u16_le(&mut self.buf, p + 20, VALUE_OFF);
        let v = p + usize::from(VALUE_OFF);
        write_u64_le(&mut self.buf, v, parent_ref);
        write_u64_le(&mut self.buf, v + 40, alloc_size);
        write_u64_le(&mut self.buf, v + 48, real_size);
        self.buf[v + 64] = name.len() as u8;
        self.buf[v + 65] = ns_type;
        for (i, ch) in name.iter().enumerate() {
            write_u16_le(&mut self.buf, v + 66 + i * 2, *ch);
        }
        self.write_pos += rec_len as usize;
    }

    fn add_resident_data(&mut self, secret_payload: &[u8], stream_name: &[u16]) {
        let name_bytes = (stream_name.len() * 2) as u32;
        let name_off: u16 = 24;
        let value_off = ((24 + name_bytes + 7) & !7) as u16;
        let value_len = secret_payload.len() as u32;
        let rec_len = (u32::from(value_off) + value_len + 7) & !7;
        let p = self.write_pos;
        write_u32_le(&mut self.buf, p, 0x80);
        write_u32_le(&mut self.buf, p + 4, rec_len);
        self.buf[p + 8] = 0;
        self.buf[p + 9] = stream_name.len() as u8;
        write_u16_le(
            &mut self.buf,
            p + 10,
            if stream_name.is_empty() { 0 } else { name_off },
        );
        write_u32_le(&mut self.buf, p + 16, value_len);
        write_u16_le(&mut self.buf, p + 20, value_off);
        for (i, ch) in stream_name.iter().enumerate() {
            write_u16_le(&mut self.buf, p + usize::from(name_off) + i * 2, *ch);
        }
        let val_start = p + usize::from(value_off);
        self.buf[val_start..val_start + secret_payload.len()].copy_from_slice(secret_payload);
        self.write_pos += rec_len as usize;
    }

    #[allow(clippy::too_many_arguments)]
    fn add_non_resident_data(
        &mut self,
        lowest_vcn: u64,
        alloc_len: u64,
        data_size: u64,
        stream_name: &[u16],
        attr_flags: u16,
        compression_unit: u8,
        total_allocated: u64,
    ) {
        let has_total_allocated = compression_unit != 0 && (attr_flags & (0x0001 | 0x8000)) != 0;
        let base_header_len = if has_total_allocated { 72u32 } else { 64u32 };
        let name_bytes = (stream_name.len() * 2) as u32;
        let rec_len = (base_header_len + name_bytes + 7) & !7;
        let p = self.write_pos;
        write_u32_le(&mut self.buf, p, 0x80);
        write_u32_le(&mut self.buf, p + 4, rec_len);
        self.buf[p + 8] = 1;
        self.buf[p + 9] = stream_name.len() as u8;
        write_u16_le(
            &mut self.buf,
            p + 10,
            if stream_name.is_empty() {
                0
            } else {
                base_header_len as u16
            },
        );
        write_u16_le(&mut self.buf, p + 12, attr_flags);
        write_u64_le(&mut self.buf, p + 16, lowest_vcn);
        write_u64_le(&mut self.buf, p + 24, lowest_vcn);
        self.buf[p + 34] = compression_unit;
        write_u64_le(&mut self.buf, p + 40, alloc_len);
        write_u64_le(&mut self.buf, p + 48, data_size);
        write_u64_le(&mut self.buf, p + 56, data_size);
        if has_total_allocated {
            write_u64_le(&mut self.buf, p + 64, total_allocated);
        }
        for (i, ch) in stream_name.iter().enumerate() {
            write_u16_le(&mut self.buf, p + base_header_len as usize + i * 2, *ch);
        }
        self.write_pos += rec_len as usize;
    }

    fn add_attribute_list(&mut self) {
        const REC_LEN: u32 = 32;
        let p = self.write_pos;
        write_u32_le(&mut self.buf, p, 0x20);
        write_u32_le(&mut self.buf, p + 4, REC_LEN);
        self.buf[p + 8] = 0;
        write_u32_le(&mut self.buf, p + 16, 0);
        write_u16_le(&mut self.buf, p + 20, 24);
        self.write_pos += REC_LEN as usize;
    }

    #[allow(clippy::too_many_arguments)]
    fn add_non_resident_data_with_runs(
        &mut self,
        mapping_pairs: &[u8],
        alloc_len: u64,
        data_size: u64,
        valid_data_length: u64,
        attr_flags: u16,
        lowest_vcn: u64,
        data_runs_offset: u16,
    ) {
        let raw_len = u32::from(data_runs_offset) + mapping_pairs.len() as u32;
        let rec_len = (raw_len + 7) & !7;
        let p = self.write_pos;
        write_u32_le(&mut self.buf, p, 0x80);
        write_u32_le(&mut self.buf, p + 4, rec_len);
        self.buf[p + 8] = 1;
        self.buf[p + 9] = 0;
        write_u16_le(&mut self.buf, p + 12, attr_flags);
        write_u64_le(&mut self.buf, p + 16, lowest_vcn);
        write_u64_le(&mut self.buf, p + 24, lowest_vcn);
        write_u16_le(&mut self.buf, p + 32, data_runs_offset);
        write_u64_le(&mut self.buf, p + 40, alloc_len);
        write_u64_le(&mut self.buf, p + 48, data_size);
        write_u64_le(&mut self.buf, p + 56, valid_data_length);
        let run_start = p + usize::from(data_runs_offset);
        self.buf[run_start..run_start + mapping_pairs.len()].copy_from_slice(mapping_pairs);
        self.write_pos += rec_len as usize;
    }

    fn finalize_without_usa(&mut self) {
        write_u32_le(&mut self.buf, self.write_pos, 0xFFFF_FFFF);
        self.write_pos += 8;
        write_u32_le(&mut self.buf, 24, self.write_pos as u32);
    }

    fn finalize(&mut self, usn: u16, write_on_disk_protection: bool) {
        self.finalize_without_usa();
        let sector_count = self.buf.len() / UPDATE_SEQUENCE_STRIDE;
        let usa_off = 48usize;
        write_u16_le(&mut self.buf, usa_off, usn);
        for s in 0..sector_count {
            let tail_off = (s + 1) * UPDATE_SEQUENCE_STRIDE - 2;
            let t0 = self.buf[tail_off];
            let t1 = self.buf[tail_off + 1];
            self.buf[usa_off + (s + 1) * 2] = t0;
            self.buf[usa_off + (s + 1) * 2 + 1] = t1;
            if write_on_disk_protection {
                write_u16_le(&mut self.buf, tail_off, usn);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_usn_v2_record(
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
    write_u32_le(&mut buf, 52, attrs);
    write_u16_le(&mut buf, 56, name_bytes as u16);
    write_u16_le(&mut buf, 58, USN_RECORD_V2_MIN_SIZE as u16);
    for (i, ch) in name.iter().enumerate() {
        write_u16_le(&mut buf, USN_RECORD_V2_MIN_SIZE + i * 2, *ch);
    }
    buf
}

#[allow(clippy::too_many_arguments)]
fn build_usn_v3_record(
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
    write_u32_le(&mut buf, 68, attrs);
    write_u16_le(&mut buf, 72, name_bytes as u16);
    write_u16_le(&mut buf, 74, USN_RECORD_V3_MIN_SIZE as u16);
    for (i, ch) in name.iter().enumerate() {
        write_u16_le(&mut buf, USN_RECORD_V3_MIN_SIZE + i * 2, *ch);
    }
    buf
}

// ---------------------------------------------------------------------------
// USA fixup & header validation
// ---------------------------------------------------------------------------

#[test]
fn fixup_restores_512_byte_strides_on_4kn_and_is_idempotent() {
    let mut b = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    b.add_standard_info(1000, 2000, 3000, 0x20);
    b.add_file_name(5, 4096, 1234, 1, &utf16("notes.txt"));
    write_u16_le(&mut b.buf, 510, 0xCAFE);
    write_u16_le(&mut b.buf, 1022, 0xBEEF);
    b.finalize(0x1337, true);

    // 4Kn volume geometry (bytes_per_sector = 4096) still fixes up 512-byte strides.
    assert_eq!(apply_fixup_and_validate(&mut b.buf, 4096), FixupResult::Ok);
    assert_eq!(read_u16_le(&b.buf, 510), 0xCAFE);
    assert_eq!(read_u16_le(&b.buf, 1022), 0xBEEF);

    // Idempotent when already restored.
    assert_eq!(apply_fixup_and_validate(&mut b.buf, 512), FixupResult::Ok);
    assert_eq!(read_u16_le(&b.buf, 510), 0xCAFE);
    assert_eq!(read_u16_le(&b.buf, 1022), 0xBEEF);
}

#[test]
fn fixup_rejects_bad_signature_unused_torn_sector_and_malformed_headers() {
    let mut bad_sig = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    bad_sig.finalize(0x0042, true);
    bad_sig.buf[0..4].copy_from_slice(b"BAAD");
    assert_eq!(
        apply_fixup_and_validate(&mut bad_sig.buf, 512),
        FixupResult::NotAFileRecord
    );

    let mut unused = SyntheticMftBuilder::new(1024, 0x0000);
    unused.finalize(0x0042, true);
    assert_eq!(
        apply_fixup_and_validate(&mut unused.buf, 512),
        FixupResult::NotInUse
    );

    // Torn sector: sector 0 has USN, sector 1 has mismatched garbage.
    let mut torn = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    write_u16_le(&mut torn.buf, 510, 0x1111);
    write_u16_le(&mut torn.buf, 1022, 0x2222);
    torn.finalize(0x0042, true);
    write_u16_le(&mut torn.buf, 1022, 0x9999);
    assert_eq!(
        apply_fixup_and_validate(&mut torn.buf, 512),
        FixupResult::Malformed
    );

    // Bad sizes and bytes_per_sector == 0.
    assert_eq!(
        apply_fixup_and_validate(&mut [], 512),
        FixupResult::Malformed
    );
    assert_eq!(
        apply_fixup_and_validate(&mut [0u8; 511], 512),
        FixupResult::Malformed
    );
    assert_eq!(
        apply_fixup_and_validate(&mut [0u8; 600], 512),
        FixupResult::Malformed
    );
    assert_eq!(
        apply_fixup_and_validate(&mut torn.buf.clone(), 0),
        FixupResult::Malformed
    );

    // Unaligned USA offset (odd) rejected.
    let mut bad_usa = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    bad_usa.finalize(0x0042, true);
    write_u16_le(&mut bad_usa.buf, 4, 49);
    assert_eq!(
        apply_fixup_and_validate(&mut bad_usa.buf, 512),
        FixupResult::Malformed
    );
}

// ---------------------------------------------------------------------------
// Allowlisted attributes, extension records, and $DATA safety
// ---------------------------------------------------------------------------

#[test]
fn prefers_win32_name_merges_directory_flag_and_never_leaks_data_content() {
    let mut dir =
        SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG | FILE_RECORD_DIRECTORY_FLAG);
    dir.add_standard_info(111, 222, 333, 0x0000_0001);
    dir.add_file_name(5, 0, 0, 2 /* DOS */, &utf16("LONGFO~1"));
    dir.add_file_name(5, 8192, 4096, 1 /* Win32 */, &utf16("LongFolderName"));
    dir.add_resident_data(b"TOP_SECRET_RESIDENT_FILE_CONTENT", &[]);
    dir.finalize(0x0101, true);

    assert_eq!(apply_fixup_and_validate(&mut dir.buf, 512), FixupResult::Ok);
    let parsed = parse_mft_attributes(&dir.buf).expect("valid directory record");
    assert_eq!(parsed.file_name, utf16("LongFolderName"));
    assert_eq!(parsed.parent_file_reference_number, 5);
    assert_eq!(parsed.creation_time, 111);
    assert_eq!(parsed.last_modified_time, 222);
    assert_eq!(parsed.last_access_time, 333);
    // Directories keep $FILE_NAME sizes even when resident $DATA exists.
    assert_eq!(parsed.size_bytes, 4096);
    assert_eq!(parsed.allocated_size_bytes, 8192);
    assert_ne!(parsed.file_attributes & FILE_ATTRIBUTE_DIRECTORY, 0);
    assert_ne!(parsed.file_attributes & 0x01, 0);

    // DOS-only record succeeds when no Win32 name exists.
    let mut dos_only = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    dos_only.add_standard_info(1, 2, 3, 0x20);
    dos_only.add_file_name(5, 512, 12, 2, &utf16("SHORT.TXT"));
    dos_only.finalize(0x0202, true);
    assert_eq!(
        apply_fixup_and_validate(&mut dos_only.buf, 512),
        FixupResult::Ok
    );
    let parsed_dos = parse_mft_attributes(&dos_only.buf).expect("valid dos-only record");
    assert_eq!(parsed_dos.file_name, utf16("SHORT.TXT"));
}

#[test]
fn isolates_malformed_attributes_without_infinite_loops() {
    // Zero-length attribute record fails cleanly.
    let mut zero_len = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    zero_len.add_standard_info(1, 2, 3, 0);
    let bad_attr_pos = zero_len.write_pos;
    write_u32_le(&mut zero_len.buf, bad_attr_pos, 0x30);
    write_u32_le(&mut zero_len.buf, bad_attr_pos + 4, 0);
    write_u32_le(&mut zero_len.buf, 24, 512);
    assert_eq!(parse_mft_attributes(&zero_len.buf), None);

    // Truncated $STANDARD_INFORMATION (< 36 bytes) rejects whole record.
    let mut short_si = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    let p = short_si.write_pos;
    write_u32_le(&mut short_si.buf, p, 0x10);
    write_u32_le(&mut short_si.buf, p + 4, 48);
    short_si.buf[p + 8] = 0;
    write_u32_le(&mut short_si.buf, p + 16, 20);
    write_u16_le(&mut short_si.buf, p + 20, 24);
    short_si.write_pos += 48;
    short_si.add_file_name(5, 0, 0, 1, &utf16("file.txt"));
    short_si.finalize(0x0005, false);
    assert_eq!(parse_mft_attributes(&short_si.buf), None);

    // Missing end marker rejects record.
    let mut no_end = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    no_end.add_standard_info(1, 2, 3, 0);
    no_end.add_file_name(5, 0, 0, 1, &utf16("file.txt"));
    write_u32_le(&mut no_end.buf, 24, no_end.write_pos as u32);
    assert_eq!(parse_mft_attributes(&no_end.buf), None);

    // value_offset + value_length > record_length rejects record.
    let mut overflow_val = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    overflow_val.add_standard_info(1, 2, 3, 0);
    let fn_pos = overflow_val.write_pos;
    overflow_val.add_file_name(5, 0, 0, 1, &utf16("abc"));
    write_u32_le(&mut overflow_val.buf, fn_pos + 16, 999);
    overflow_val.finalize(0x0007, false);
    assert_eq!(parse_mft_attributes(&overflow_val.buf), None);
}

#[test]
fn unnamed_resident_and_non_resident_data_header_sizes_and_malformed_rejections() {
    // 13-byte resident $DATA -> 16 allocated, and secret content never appears in ParsedMftRecord.
    let mut b13 = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    b13.add_standard_info(10, 20, 30, 0x20);
    b13.add_file_name(5, 0, 0, 1, &utf16("small.txt"));
    b13.add_resident_data(b"SECRET_13BYTE", &[]);
    b13.finalize(0x0301, true);
    assert_eq!(apply_fixup_and_validate(&mut b13.buf, 512), FixupResult::Ok);
    let p13 = parse_mft_attributes(&b13.buf).expect("valid 13-byte resident");
    assert_eq!(p13.file_name, utf16("small.txt"));
    assert_eq!(p13.size_bytes, 13);
    assert_eq!(p13.allocated_size_bytes, 16);

    // 0-byte resident $DATA -> 0 / 0.
    let mut b0 = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    b0.add_standard_info(10, 20, 30, 0x20);
    b0.add_file_name(5, 4096, 999, 1, &utf16("empty.txt"));
    b0.add_resident_data(b"", &[]);
    b0.finalize(0x0302, true);
    assert_eq!(apply_fixup_and_validate(&mut b0.buf, 512), FixupResult::Ok);
    let p0 = parse_mft_attributes(&b0.buf).expect("valid 0-byte resident");
    assert_eq!(p0.size_bytes, 0);
    assert_eq!(p0.allocated_size_bytes, 0);

    // 8-byte exact resident $DATA -> 8 / 8.
    let mut b8 = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    b8.add_standard_info(10, 20, 30, 0x20);
    b8.add_file_name(5, 0, 0, 1, &utf16("exact8.bin"));
    b8.add_resident_data(b"12345678", &[]);
    b8.finalize(0x0303, true);
    assert_eq!(apply_fixup_and_validate(&mut b8.buf, 512), FixupResult::Ok);
    let p8 = parse_mft_attributes(&b8.buf).expect("valid 8-byte resident");
    assert_eq!(p8.size_bytes, 8);
    assert_eq!(p8.allocated_size_bytes, 8);

    // Primary unnamed non-resident $DATA overrides stale $FILE_NAME sizes.
    let mut primary = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    primary.add_standard_info(100, 200, 300, 0x20);
    primary.add_file_name(5, 4096, 100, 1, &utf16("growing.log"));
    primary.add_non_resident_data(0, 65536, 54321, &[], 0, 0, 0);
    primary.finalize(0x0401, true);
    assert_eq!(
        apply_fixup_and_validate(&mut primary.buf, 512),
        FixupResult::Ok
    );
    let parsed_primary = parse_mft_attributes(&primary.buf).expect("valid non-resident");
    assert_eq!(parsed_primary.size_bytes, 54321);
    assert_eq!(parsed_primary.allocated_size_bytes, 65536);

    // Compressed non-resident primary extent reads TotalAllocated (offset 64).
    let mut compressed = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    compressed.add_standard_info(100, 200, 300, 0x20);
    compressed.add_file_name(5, 4096, 100, 1, &utf16("compressed.bin"));
    compressed.add_non_resident_data(0, 65536, 54321, &[], 0x0001, 4, 16384);
    compressed.finalize(0x0402, true);
    assert_eq!(
        apply_fixup_and_validate(&mut compressed.buf, 512),
        FixupResult::Ok
    );
    let parsed_comp = parse_mft_attributes(&compressed.buf).expect("valid compressed");
    assert_eq!(parsed_comp.size_bytes, 54321);
    assert_eq!(parsed_comp.allocated_size_bytes, 16384);

    // Named ADS and non-zero lowest_vcn extents are ignored in favor of primary unnamed $DATA.
    let mut mixed = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    mixed.add_standard_info(100, 200, 300, 0x20);
    mixed.add_file_name(5, 4096, 100, 1, &utf16("video.mp4"));
    mixed.add_resident_data(b"ZoneId=3", &utf16("Zone.Identifier"));
    mixed.add_non_resident_data(0, 1_048_576, 999_999, &utf16("AltStream"), 0, 0, 0);
    mixed.add_non_resident_data(16, 888_888, 777_777, &[], 0, 0, 0);
    mixed.add_non_resident_data(0, 32768, 25000, &[], 0, 0, 0);
    mixed.finalize(0x0403, true);
    assert_eq!(
        apply_fixup_and_validate(&mut mixed.buf, 512),
        FixupResult::Ok
    );
    let parsed_mixed = parse_mft_attributes(&mixed.buf).expect("valid mixed");
    assert_eq!(parsed_mixed.size_bytes, 25000);
    assert_eq!(parsed_mixed.allocated_size_bytes, 32768);

    // Only named ADS + non-zero lowest_vcn -> falls back to $FILE_NAME.
    let mut ads_only = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    ads_only.add_standard_info(100, 200, 300, 0x20);
    ads_only.add_file_name(5, 8192, 2500, 1, &utf16("fallback.dat"));
    ads_only.add_non_resident_data(0, 1_048_576, 999_999, &utf16("Zone.Identifier"), 0, 0, 0);
    ads_only.add_non_resident_data(8, 65536, 40000, &[], 0, 0, 0);
    ads_only.finalize(0x0404, true);
    assert_eq!(
        apply_fixup_and_validate(&mut ads_only.buf, 512),
        FixupResult::Ok
    );
    let parsed_fb = parse_mft_attributes(&ads_only.buf).expect("valid fallback");
    assert_eq!(parsed_fb.size_bytes, 2500);
    assert_eq!(parsed_fb.allocated_size_bytes, 8192);

    // Malformed unnamed $DATA headers MUST be rejected:
    // 1) Resident value_length > record_length
    let mut bad1 = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    bad1.add_standard_info(1, 2, 3, 0x20);
    bad1.add_file_name(5, 0, 0, 1, &utf16("bad1.bin"));
    let p1 = bad1.write_pos;
    bad1.add_resident_data(b"abcd", &[]);
    write_u32_le(&mut bad1.buf, p1 + 16, 512);
    bad1.finalize(0x0405, false);
    assert_eq!(parse_mft_attributes(&bad1.buf), None);

    // 2) Resident value_offset < 24
    let mut bad2 = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    bad2.add_standard_info(1, 2, 3, 0x20);
    bad2.add_file_name(5, 0, 0, 1, &utf16("bad2.bin"));
    let p2 = bad2.write_pos;
    bad2.add_resident_data(b"abcd", &[]);
    write_u16_le(&mut bad2.buf, p2 + 20, 16);
    bad2.finalize(0x0406, false);
    assert_eq!(parse_mft_attributes(&bad2.buf), None);

    // 3) Non-resident record_length < 64
    let mut bad3 = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    bad3.add_standard_info(1, 2, 3, 0x20);
    bad3.add_file_name(5, 0, 0, 1, &utf16("bad3.bin"));
    let p3 = bad3.write_pos;
    write_u32_le(&mut bad3.buf, p3, 0x80);
    write_u32_le(&mut bad3.buf, p3 + 4, 48);
    bad3.buf[p3 + 8] = 1;
    bad3.write_pos += 48;
    bad3.finalize(0x0407, false);
    assert_eq!(parse_mft_attributes(&bad3.buf), None);

    // 4) Compressed non-resident record_length == 64 (< 72)
    let mut bad4 = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    bad4.add_standard_info(1, 2, 3, 0x20);
    bad4.add_file_name(5, 0, 0, 1, &utf16("bad4.bin"));
    let p4 = bad4.write_pos;
    write_u32_le(&mut bad4.buf, p4, 0x80);
    write_u32_le(&mut bad4.buf, p4 + 4, 64);
    bad4.buf[p4 + 8] = 1;
    write_u16_le(&mut bad4.buf, p4 + 12, 0x0001);
    write_u64_le(&mut bad4.buf, p4 + 16, 0);
    bad4.buf[p4 + 34] = 4;
    bad4.write_pos += 64;
    bad4.finalize(0x0408, false);
    assert_eq!(parse_mft_attributes(&bad4.buf), None);

    // 5) Invalid form_code == 2
    let mut bad5 = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    bad5.add_standard_info(1, 2, 3, 0x20);
    bad5.add_file_name(5, 0, 0, 1, &utf16("bad5.bin"));
    let p5 = bad5.write_pos;
    write_u32_le(&mut bad5.buf, p5, 0x80);
    write_u32_le(&mut bad5.buf, p5 + 4, 64);
    bad5.buf[p5 + 8] = 2;
    bad5.write_pos += 64;
    bad5.finalize(0x0409, false);
    assert_eq!(parse_mft_attributes(&bad5.buf), None);
}

#[test]
fn rejects_extension_records_with_non_zero_base_file_record_segment() {
    let mut ext = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    ext.set_base_file_record_segment(0x0001_0000_0000_002A);
    ext.add_standard_info(10, 20, 30, 0x20);
    ext.add_file_name(5, 4096, 123, 1, &utf16("extension_child.txt"));
    ext.finalize(0x0501, true);
    assert_eq!(apply_fixup_and_validate(&mut ext.buf, 512), FixupResult::Ok);
    assert_eq!(parse_mft_attributes(&ext.buf), None);

    let mut ext_min = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    ext_min.set_base_file_record_segment(1);
    ext_min.add_standard_info(10, 20, 30, 0x20);
    ext_min.add_file_name(5, 4096, 123, 1, &utf16("ext_min.txt"));
    ext_min.finalize(0x0502, true);
    assert_eq!(
        apply_fixup_and_validate(&mut ext_min.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_attributes(&ext_min.buf), None);

    let mut base = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    base.set_base_file_record_segment(0);
    base.add_standard_info(10, 20, 30, 0x20);
    base.add_file_name(5, 4096, 123, 1, &utf16("base_record.txt"));
    base.finalize(0x0503, true);
    assert_eq!(
        apply_fixup_and_validate(&mut base.buf, 512),
        FixupResult::Ok
    );
    let parsed_base = parse_mft_attributes(&base.buf).expect("valid base record");
    assert_eq!(parsed_base.file_name, utf16("base_record.txt"));
}

// ---------------------------------------------------------------------------
// $MFT data runs
// ---------------------------------------------------------------------------

#[test]
fn parse_mft_data_runs_decodes_multi_run_deltas_and_clamps_valid_data_size() {
    let runs = [
        0x21u8, 0x10, 0x34, 0x12, // len=16, delta=+4660 -> lcn=4660
        0x22, 0x2C, 0x01, 0x38, 0xFF, // len=300, delta=-200 -> lcn=4460
        0x11, 0x05, 0xC4, // len=5, delta=-60 -> lcn=4400
        0x31, 0x08, 0x00, 0x00, 0x01, // len=8, delta=+65536 -> lcn=69936
        0x00, // terminator
    ];

    // Case 1: validDataLength == 0 -> falls back to dataSize.
    let mut zero_vdl = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    zero_vdl.add_standard_info(10, 20, 30, 0x06);
    zero_vdl.add_file_name(5, 0, 0, 1, &utf16("$MFT"));
    zero_vdl.add_non_resident_data_with_runs(&runs, 1_347_584, 1_048_576, 0, 0, 0, 64);
    zero_vdl.finalize(0x0601, true);
    assert_eq!(
        apply_fixup_and_validate(&mut zero_vdl.buf, 512),
        FixupResult::Ok
    );
    let parsed = parse_mft_data_runs(&zero_vdl.buf, 100_000).expect("valid runs");
    assert_eq!(
        parsed.extents,
        vec![
            MftExtent {
                lcn: 4660,
                cluster_count: 16
            },
            MftExtent {
                lcn: 4460,
                cluster_count: 300
            },
            MftExtent {
                lcn: 4400,
                cluster_count: 5
            },
            MftExtent {
                lcn: 69936,
                cluster_count: 8
            },
        ]
    );
    assert_eq!(parsed.valid_data_size, 1_048_576);

    // Case 2: 0 < validDataLength < dataSize -> clamps to validDataLength.
    let mut smaller = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    smaller.add_standard_info(10, 20, 30, 0x06);
    smaller.add_file_name(5, 0, 0, 1, &utf16("$MFT"));
    smaller.add_non_resident_data_with_runs(&runs, 1_347_584, 1_048_576, 524_288, 0, 0, 64);
    smaller.finalize(0x0602, true);
    assert_eq!(
        apply_fixup_and_validate(&mut smaller.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(
        parse_mft_data_runs(&smaller.buf, 100_000)
            .expect("valid smaller vdl")
            .valid_data_size,
        524_288
    );

    // Case 3: validDataLength > dataSize -> clamps to dataSize.
    let mut larger = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    larger.add_standard_info(10, 20, 30, 0x06);
    larger.add_file_name(5, 0, 0, 1, &utf16("$MFT"));
    larger.add_non_resident_data_with_runs(&runs, 1_347_584, 1_048_576, 2_097_152, 0, 0, 64);
    larger.finalize(0x0603, true);
    assert_eq!(
        apply_fixup_and_validate(&mut larger.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(
        parse_mft_data_runs(&larger.buf, 100_000)
            .expect("valid larger vdl")
            .valid_data_size,
        1_048_576
    );
}

#[test]
fn parse_mft_data_runs_rejects_attr_list_sparse_negative_overflow_and_extent_cap() {
    let simple_run = [0x11u8, 0x32, 0x64, 0x00]; // lcn=100, count=50

    // 1) $ATTRIBUTE_LIST present
    let mut with_al = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    with_al.add_standard_info(10, 20, 30, 0x06);
    with_al.add_attribute_list();
    with_al.add_non_resident_data_with_runs(&simple_run, 204_800, 204_800, 204_800, 0, 0, 64);
    with_al.finalize(0x0701, true);
    assert_eq!(
        apply_fixup_and_validate(&mut with_al.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&with_al.buf, 1000), None);

    // 2) Sparse run (off_bytes == 0)
    let mut sparse_run = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    sparse_run.add_standard_info(10, 20, 30, 0x06);
    sparse_run.add_non_resident_data_with_runs(&[0x01, 0x10, 0x00], 65536, 65536, 65536, 0, 0, 64);
    sparse_run.finalize(0x0702, true);
    assert_eq!(
        apply_fixup_and_validate(&mut sparse_run.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&sparse_run.buf, 1000), None);

    // 2b) Sparse / compressed attribute flags on $MFT $DATA
    let mut sparse_flag = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    sparse_flag.add_standard_info(10, 20, 30, 0x06);
    sparse_flag.add_non_resident_data_with_runs(
        &simple_run,
        204_800,
        204_800,
        204_800,
        0x8000,
        0,
        64,
    );
    sparse_flag.finalize(0x0702, true);
    assert_eq!(
        apply_fixup_and_validate(&mut sparse_flag.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&sparse_flag.buf, 1000), None);

    // 3) Negative accumulated LCN (+10 then -11 = -1)
    let mut neg_lcn = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    neg_lcn.add_standard_info(10, 20, 30, 0x06);
    neg_lcn.add_non_resident_data_with_runs(
        &[0x11, 0x04, 0x0A, 0x11, 0x04, 0xF5, 0x00],
        32768,
        32768,
        32768,
        0,
        0,
        64,
    );
    neg_lcn.finalize(0x0703, true);
    assert_eq!(
        apply_fixup_and_validate(&mut neg_lcn.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&neg_lcn.buf, 1000), None);

    // 4) Out-of-volume extent (lcn=100, count=50 -> requires >= 150 clusters)
    let mut out_of_vol = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    out_of_vol.add_standard_info(10, 20, 30, 0x06);
    out_of_vol.add_non_resident_data_with_runs(&simple_run, 204_800, 204_800, 204_800, 0, 0, 64);
    out_of_vol.finalize(0x0704, true);
    assert_eq!(
        apply_fixup_and_validate(&mut out_of_vol.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&out_of_vol.buf, 149), None);
    assert_eq!(parse_mft_data_runs(&out_of_vol.buf, 0), None);
    assert!(parse_mft_data_runs(&out_of_vol.buf, 150).is_some());

    // 5) LCN addition overflow (exceeds u64::MAX)
    let mut overflow_lcn = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    overflow_lcn.add_standard_info(10, 20, 30, 0x06);
    overflow_lcn.add_non_resident_data_with_runs(
        &[
            0x81, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F, // +i64::MAX
            0x81, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0x7F, // +(i64::MAX) = u64::MAX - 1
            0x11, 0x01, 0x02, // +2 overflows u64::MAX!
            0x00,
        ],
        4096,
        4096,
        4096,
        0,
        0,
        64,
    );
    overflow_lcn.finalize(0x0704, true);
    assert_eq!(
        apply_fixup_and_validate(&mut overflow_lcn.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&overflow_lcn.buf, u64::MAX), None);

    // 6) Truncated mapping pair
    let mut trunc = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    trunc.add_standard_info(10, 20, 30, 0x06);
    trunc.add_non_resident_data_with_runs(
        &[0x44, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07],
        4096,
        4096,
        4096,
        0,
        0,
        64,
    );
    trunc.finalize(0x0705, true);
    assert_eq!(
        apply_fixup_and_validate(&mut trunc.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&trunc.buf, 100_000), None);

    // 7) Missing 0x00 terminator before end of attribute (exact 8-byte runs with no 0x00 terminator byte)
    let mut no_term = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    no_term.add_standard_info(10, 20, 30, 0x06);
    no_term.add_non_resident_data_with_runs(
        &[0x21, 0x04, 0x0A, 0x00, 0x21, 0x04, 0x05, 0x00],
        32768,
        32768,
        32768,
        0,
        0,
        64,
    );
    no_term.finalize(0x0706, true);
    assert_eq!(
        apply_fixup_and_validate(&mut no_term.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&no_term.buf, 100_000), None);

    // 8) Resident $DATA and empty buffer fail closed
    let mut res_only = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    res_only.add_standard_info(10, 20, 30, 0x06);
    res_only.add_resident_data(b"not_nonresident", &[]);
    res_only.finalize(0x0707, true);
    assert_eq!(
        apply_fixup_and_validate(&mut res_only.buf, 512),
        FixupResult::Ok
    );
    assert_eq!(parse_mft_data_runs(&res_only.buf, 1000), None);
    assert_eq!(parse_mft_data_runs(&[], 1000), None);

    // 9) > 65536 extents rejected fail closed (while 65536 succeeds, matching C++ pre-push check)
    assert_eq!(MAX_MFT_DATA_RUN_EXTENTS, 65_536);
    let mut too_many_runs = Vec::with_capacity((MAX_MFT_DATA_RUN_EXTENTS + 1) * 3 + 1);
    for _ in 0..=MAX_MFT_DATA_RUN_EXTENTS {
        too_many_runs.extend_from_slice(&[0x11, 0x01, 0x01]);
    }
    too_many_runs.push(0x00);

    let mut big_ok = SyntheticMftBuilder::new(256 * 1024, FILE_RECORD_IN_USE_FLAG);
    big_ok.add_standard_info(10, 20, 30, 0x06);
    big_ok.add_non_resident_data_with_runs(
        &too_many_runs[3..], // 65536 runs + terminator
        4096,
        4096,
        4096,
        0,
        0,
        64,
    );
    big_ok.finalize_without_usa();
    assert_eq!(
        parse_mft_data_runs(&big_ok.buf, 1_000_000)
            .expect("65536 extents valid")
            .extents
            .len(),
        MAX_MFT_DATA_RUN_EXTENTS
    );

    let mut big_reject = SyntheticMftBuilder::new(256 * 1024, FILE_RECORD_IN_USE_FLAG);
    big_reject.add_standard_info(10, 20, 30, 0x06);
    big_reject.add_non_resident_data_with_runs(&too_many_runs, 4096, 4096, 4096, 0, 0, 64);
    big_reject.finalize_without_usa();
    assert_eq!(parse_mft_data_runs(&big_reject.buf, 1_000_000), None);
}

// ---------------------------------------------------------------------------
// USN V2 & V3 decoding + high-64-bit FRN fail-closed rejection
// ---------------------------------------------------------------------------

#[test]
fn usn_v2_and_v3_decoding_and_fail_closed_rejections() {
    let name = utf16("delta.log");
    let name_bytes = (name.len() * 2) as u16;

    let v2 = build_usn_v2_record(
        0x0001_0000_0000_0042,
        5,
        987_654,
        1_337_000_000,
        0x0000_0002,
        0x20,
        &name,
        false,
    );
    let dec_v2 = decode_usn_record(&v2).expect("valid V2");
    assert_eq!(dec_v2.major_version, 2);
    assert_eq!(dec_v2.usn, 987_654);
    assert_eq!(dec_v2.file_reference_number, 0x0001_0000_0000_0042);
    assert_eq!(dec_v2.parent_file_reference_number, 5);
    assert_eq!(dec_v2.file_name_length, name_bytes);
    assert_eq!(dec_v2.file_name_offset, USN_RECORD_V2_MIN_SIZE as u16);
    assert_eq!(dec_v2.file_name, name);

    let v3 = build_usn_v3_record(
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
    let dec_v3 = decode_usn_record(&v3).expect("valid V3");
    assert_eq!(dec_v3.major_version, 3);
    assert_eq!(dec_v3.file_reference_number, 0x0002_0000_0000_0099);
    assert_eq!(dec_v3.parent_file_reference_number, 5);
    assert_eq!(dec_v3.usn, 112_233);
    assert_eq!(dec_v3.file_name, name);

    // High 64 bits non-zero in FRN or parent FRN MUST fail closed (never truncate).
    let bad_frn_hi = build_usn_v3_record(1, 1, 5, 0, 10, 0, 0, 0, &utf16("ab"), false);
    assert_eq!(decode_usn_record(&bad_frn_hi), None);

    let bad_parent_hi = build_usn_v3_record(1, 0, 5, 1, 10, 0, 0, 0, &utf16("ab"), false);
    assert_eq!(decode_usn_record(&bad_parent_hi), None);

    // Unsupported major version (V4)
    let mut v4 = v3.clone();
    write_u16_le(&mut v4, 4, 4);
    assert_eq!(decode_usn_record(&v4), None);

    // Odd UTF-16 byte length
    let mut odd_len = build_usn_v2_record(1, 5, 10, 0, 0, 0, &utf16("abc"), false);
    write_u16_le(&mut odd_len, 56, 3);
    assert_eq!(decode_usn_record(&odd_len), None);

    // FileNameOffset overlapping fixed fields
    let mut bad_off = build_usn_v2_record(1, 5, 10, 0, 0, 0, &utf16("ab"), false);
    write_u16_le(&mut bad_off, 58, (USN_RECORD_V2_MIN_SIZE - 2) as u16);
    assert_eq!(decode_usn_record(&bad_off), None);

    // RecordLength exceeding slice
    let mut bad_rec_len = build_usn_v2_record(1, 5, 10, 0, 0, 0, &utf16("ab"), false);
    let declared = bad_rec_len.len() as u32 + 8;
    write_u32_le(&mut bad_rec_len, 0, declared);
    assert_eq!(decode_usn_record(&bad_rec_len), None);

    // Filename length > 255 rejected, 255 accepted
    let too_long = build_usn_v2_record(
        1,
        5,
        10,
        0,
        0,
        0,
        &vec![u16::from(b'a'); MAX_USN_FILE_NAME_CHARS + 1],
        false,
    );
    assert_eq!(decode_usn_record(&too_long), None);

    let max_ok = build_usn_v2_record(
        1,
        5,
        10,
        0,
        0,
        0,
        &vec![u16::from(b'a'); MAX_USN_FILE_NAME_CHARS],
        false,
    );
    assert_eq!(
        decode_usn_record(&max_ok)
            .expect("255 chars valid")
            .file_name
            .len(),
        MAX_USN_FILE_NAME_CHARS
    );

    assert_eq!(decode_usn_record(&[]), None);
    assert_eq!(decode_usn_record(&[0u8; 4]), None);

    // Full IOCTL buffer decode & trailing garbage rejection
    let r1 = build_usn_v2_record(10, 5, 100, 1, 1, 0x20, &utf16("delta.log"), true);
    let r2 = build_usn_v3_record(20, 0, 5, 0, 200, 2, 2, 0x10, &utf16("dir"), true);
    let mut ioctl_buf = Vec::new();
    ioctl_buf.extend_from_slice(&300u64.to_le_bytes());
    ioctl_buf.extend_from_slice(&r1);
    ioctl_buf.extend_from_slice(&r2);

    let decoded_buf = decode_usn_buffer(&ioctl_buf).expect("valid buffer");
    assert_eq!(decoded_buf.next_usn, 300);
    assert_eq!(decoded_buf.records.len(), 2);

    let mut trailing = ioctl_buf;
    trailing.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
    assert_eq!(decode_usn_buffer(&trailing), None);
}

// ---------------------------------------------------------------------------
// Damaged input
// ---------------------------------------------------------------------------

/// Pseudo-random numbers that are the same in every run (xorshift64*).
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % limit
    }

    /// Changes a few places, often to values at the edge of a length or an offset.
    fn damage(&mut self, bytes: &mut [u8]) {
        for _ in 0..=self.below(4) {
            let at = self.below(bytes.len());
            let edge = [0, 1, 2, 7, 8, 0x7F, 0x80, 0xFF][self.below(8)];
            match self.below(3) {
                0 => bytes[at] ^= 1 << self.below(8),
                1 => bytes[at] = edge,
                _ => {
                    let end = (at + 1 + self.below(8)).min(bytes.len());
                    bytes[at..end].fill(edge);
                }
            }
        }
    }
}

/// Answers with damaged records, so that lists and extension records are followed.
struct DamagedSource<'a> {
    records: &'a [Vec<u8>],
    list: &'a [u8],
    random: &'a mut Random,
    asked: usize,
    lists_read: usize,
}

impl MftSource for DamagedSource<'_> {
    fn record(&mut self, segment: u64) -> Option<Vec<u8>> {
        self.asked += 1;
        // The attribute lists name record 11, which is the extension record.
        let index = if segment == 11 { 2 } else { segment as usize };
        let mut record = self.records[index % self.records.len()].clone();
        self.random.damage(&mut record);
        Some(record)
    }

    fn clusters(&mut self, _extents: &[MftExtent], length: usize) -> Option<Vec<u8>> {
        self.asked += 1;
        assert!(length <= 16 * 1024 * 1024, "asked for {length} bytes");
        self.lists_read += 1;
        let mut bytes = self.list.to_vec();
        self.random.damage(&mut bytes);
        bytes.resize(length, 0);
        Some(bytes)
    }
}

/// The service reads these bytes from the disk with the rights of the system: whatever they hold, it
/// must neither panic nor run on.
#[test]
fn damaged_records_never_panic_or_run_on() {
    let name = utf16("report.txt");
    let mut plain = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    plain.add_standard_info(1, 2, 3, 0x20);
    plain.add_file_name(5, 4096, 1234, 1, &name);
    plain.add_resident_data(b"contents", &[]);
    plain.finalize(7, true);
    let mut listed = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    listed.add_standard_info(1, 2, 3, 0x20);
    // An attribute list with one entry each for a name and for the data, in record 11.
    let mut list = Vec::new();
    for kind in [0x30u32, 0x80] {
        let mut entry = vec![0u8; 32];
        write_u32_le(&mut entry, 0, kind);
        write_u16_le(&mut entry, 4, 32);
        entry[7] = 26;
        write_u64_le(&mut entry, 16, 11);
        list.extend_from_slice(&entry);
    }
    let list_at = listed.write_pos;
    listed.add_resident_data(&list, &[]);
    write_u32_le(&mut listed.buf, list_at, 0x20);
    listed.finalize(7, true);
    let mut extension = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    extension.set_base_file_record_segment(8);
    extension.add_file_name(5, 4096, 1234, 1, &name);
    extension.add_non_resident_data_with_runs(
        &[0x21, 0x10, 0x00, 0x01, 0x11, 0x08, 0x20, 0x00],
        24 * 4096,
        90_000,
        90_000,
        0,
        0,
        64,
    );
    extension.finalize(7, true);
    let runs = [0x21, 0x10, 0x00, 0x01, 0x11, 0x08, 0x20, 0x00];
    let mut spread = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    spread.add_file_name(5, 4096, 1234, 1, &name);
    spread.add_non_resident_data_with_runs(&runs, 24 * 4096, 90_000, 90_000, 0, 0, 64);
    spread.finalize(7, true);
    // The same attribute list as above, stored outside the record.
    let mut far_list = SyntheticMftBuilder::new(1024, FILE_RECORD_IN_USE_FLAG);
    far_list.add_standard_info(1, 2, 3, 0x20);
    let far_list_at = far_list.write_pos;
    let size = list.len() as u64;
    far_list.add_non_resident_data_with_runs(&[0x11, 0x01, 0x20, 0x00], 4096, size, size, 0, 0, 64);
    write_u32_le(&mut far_list.buf, far_list_at, 0x20);
    far_list.finalize(7, true);
    let mut records = vec![
        plain.buf,
        listed.buf,
        extension.buf,
        spread.buf,
        far_list.buf,
    ];
    for record in &mut records {
        assert_eq!(apply_fixup_and_validate(record, 512), FixupResult::Ok);
    }

    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let mut runs_at = Vec::new();
    for record in &records {
        runs_at.push(record.windows(runs.len()).position(|w| w == runs));
    }
    let (mut parsed, mut merged, mut lists_read, mut runs_read) = (0, 0, 0, 0);
    for round in 0..60_000 {
        let mut record = records[round % records.len()].clone();
        random.damage(&mut record);
        if let Some(at) = runs_at[round % records.len()]
            && random.below(2) == 0
        {
            random.damage(&mut record[at..at + runs.len()]);
        }
        let _ = apply_fixup_and_validate(&mut record.clone(), 512);
        let _ = parse_mft_attributes(&record);
        if let Some(runs) = parse_mft_data_runs(&record, 1 << 20) {
            assert!(runs.extents.len() <= MAX_MFT_DATA_RUN_EXTENTS);
            runs_read += 1;
        }
        let mut source = DamagedSource {
            records: &records,
            list: &list,
            random: &mut random,
            asked: 0,
            lists_read: 0,
        };
        let found = parse_mft_file(&record, 8, 1 << 20, &mut source);
        parsed += usize::from(found.is_some());
        // The records with a list have their name in the extension record only.
        merged += usize::from(found.is_some() && matches!(round % records.len(), 1 | 4));
        lists_read += source.lists_read;
        assert!(source.asked <= 4096, "asked {} times", source.asked);
    }
    // Without these the test could pass while every record is refused at once.
    assert!(
        parsed.min(merged).min(lists_read).min(runs_read) > 1000,
        "parsed {parsed}, merged {merged}, lists {lists_read}, runs {runs_read}"
    );

    let mut journal = 77u64.to_le_bytes().to_vec();
    journal.extend(build_usn_v2_record(9, 5, 80, 1, 0x100, 0x20, &name, true));
    journal.extend(build_usn_v3_record(
        9, 0, 5, 0, 90, 1, 0x200, 0x20, &name, true,
    ));
    assert_eq!(decode_usn_buffer(&journal).unwrap().records.len(), 2);
    let mut single = 0;
    for _ in 0..60_000 {
        let mut bytes = journal.clone();
        random.damage(&mut bytes);
        bytes.truncate(1 + random.below(2 * bytes.len()));
        single += usize::from(bytes.get(8..).and_then(decode_usn_record).is_some());
        if let Some(buffer) = decode_usn_buffer(&bytes) {
            assert!(buffer.records.len() <= bytes.len() / USN_RECORD_V2_MIN_SIZE);
        }
    }
    assert!(single > 1000, "decoded {single} single records");
}
