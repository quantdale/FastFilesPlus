//! Repeatable Phase-1 performance campaign benchmarks for `ff-ntfs-parser`.
//!
//! Run with:
//! `cargo test --profile release-test -p ff-ntfs-parser --test perf_ntfs_bench -- --ignored --nocapture`

use std::hint::black_box;
use std::time::Instant;

use ff_ntfs_parser::mft::{
    FILE_RECORD_IN_USE_FLAG, FixupResult, UPDATE_SEQUENCE_STRIDE, apply_fixup_and_validate,
    parse_mft_attributes,
};
use ff_ntfs_parser::usn::{decode_usn_buffer, for_each_usn_record_view};

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn write_u16_le(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn write_u32_le(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn build_synthetic_mft_record(idx: usize) -> [u8; 1024] {
    let mut rec = [0u8; 1024];
    rec[0..4].copy_from_slice(b"FILE");
    write_u16_le(&mut rec, 4, 48); // USA offset
    write_u16_le(&mut rec, 6, 3); // 1 USN + 2 sectors
    write_u16_le(&mut rec, 20, 56); // first attr offset
    write_u16_le(&mut rec, 22, FILE_RECORD_IN_USE_FLAG);

    // $STANDARD_INFORMATION (0x10)
    let mut p = 56usize;
    write_u32_le(&mut rec, p, 0x10);
    write_u32_le(&mut rec, p + 4, 72);
    rec[p + 8] = 0;
    write_u32_le(&mut rec, p + 16, 48);
    write_u16_le(&mut rec, p + 20, 24);
    let v = p + 24;
    write_u64_le(&mut rec, v, 134_000_000_000_000_000);
    write_u64_le(&mut rec, v + 8, 134_100_000_000_000_000);
    write_u64_le(&mut rec, v + 24, 134_100_000_000_000_000);
    write_u32_le(&mut rec, v + 32, 0x20);
    p += 72;

    // DOS 8.3 $FILE_NAME (ns_type = 2) first, realistic NTFS layout
    let dos_name: Vec<u16> = format!("MOD_{:04}~1.RS", idx % 9999)
        .encode_utf16()
        .collect();
    let dos_vlen = (66 + dos_name.len() * 2) as u32;
    let dos_rlen = (24 + dos_vlen + 7) & !7;
    write_u32_le(&mut rec, p, 0x30);
    write_u32_le(&mut rec, p + 4, dos_rlen);
    rec[p + 8] = 0;
    write_u32_le(&mut rec, p + 16, dos_vlen);
    write_u16_le(&mut rec, p + 20, 24);
    let dv = p + 24;
    write_u64_le(&mut rec, dv, 5);
    write_u64_le(&mut rec, dv + 40, 4096);
    write_u64_le(&mut rec, dv + 48, 3200);
    rec[dv + 64] = dos_name.len() as u8;
    rec[dv + 65] = 2; // DOS
    for (i, &u) in dos_name.iter().enumerate() {
        write_u16_le(&mut rec, dv + 66 + i * 2, u);
    }
    p += dos_rlen as usize;

    // Win32 $FILE_NAME (ns_type = 1) second
    let win_name: Vec<u16> = format!("fastfiles_module_record_{idx:06}.rs")
        .encode_utf16()
        .collect();
    let win_vlen = (66 + win_name.len() * 2) as u32;
    let win_rlen = (24 + win_vlen + 7) & !7;
    write_u32_le(&mut rec, p, 0x30);
    write_u32_le(&mut rec, p + 4, win_rlen);
    rec[p + 8] = 0;
    write_u32_le(&mut rec, p + 16, win_vlen);
    write_u16_le(&mut rec, p + 20, 24);
    let wv = p + 24;
    write_u64_le(&mut rec, wv, 5);
    write_u64_le(&mut rec, wv + 40, 8192);
    write_u64_le(&mut rec, wv + 48, 6500);
    rec[wv + 64] = win_name.len() as u8;
    rec[wv + 65] = 1; // Win32
    for (i, &u) in win_name.iter().enumerate() {
        write_u16_le(&mut rec, wv + 66 + i * 2, u);
    }
    p += win_rlen as usize;

    // Non-resident unnamed $DATA (0x80) header (64 bytes)
    write_u32_le(&mut rec, p, 0x80);
    write_u32_le(&mut rec, p + 4, 64);
    rec[p + 8] = 1; // non-resident
    write_u64_le(&mut rec, p + 40, 16_384); // allocated
    write_u64_le(&mut rec, p + 48, 12_345); // real
    p += 64;

    // End marker
    write_u32_le(&mut rec, p, 0xFFFF_FFFF);
    write_u32_le(&mut rec, 24, (p + 8) as u32); // bytes used

    // Apply USA fixup tags
    let usn = ((idx as u16).wrapping_add(1)) | 1;
    write_u16_le(&mut rec, 48, usn);
    for s in 0..2 {
        let end = (s + 1) * UPDATE_SEQUENCE_STRIDE - 2;
        let orig = u16::from_le_bytes([rec[end], rec[end + 1]]);
        write_u16_le(&mut rec, 50 + s * 2, orig);
        write_u16_le(&mut rec, end, usn);
    }
    rec
}

fn build_synthetic_usn_v2_buffer(count: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8 + count * 120);
    buf.extend_from_slice(&123_456_789i64.to_le_bytes()); // next_usn
    for i in 0..count {
        let name: Vec<u16> = format!("changed_entry_{i:06}.rs").encode_utf16().collect();
        let name_bytes = name.len() * 2;
        let rec_len = (60 + name_bytes + 7) & !7;
        let start = buf.len();
        buf.resize(start + rec_len, 0);
        write_u32_le(&mut buf, start, rec_len as u32);
        write_u16_le(&mut buf, start + 4, 2); // major 2
        write_u16_le(&mut buf, start + 6, 0);
        write_u64_le(&mut buf, start + 8, 1000 + i as u64);
        write_u64_le(&mut buf, start + 16, 5);
        write_u64_le(&mut buf, start + 24, 10_000 + i as u64 * 80);
        write_u64_le(&mut buf, start + 32, 134_100_000_000_000_000);
        write_u32_le(&mut buf, start + 40, 0x0000_0100); // FILE_CREATE
        write_u32_le(&mut buf, start + 52, 0x20);
        write_u16_le(&mut buf, start + 56, name_bytes as u16);
        write_u16_le(&mut buf, start + 58, 60);
        for (j, &u) in name.iter().enumerate() {
            write_u16_le(&mut buf, start + 60 + j * 2, u);
        }
    }
    buf
}

fn build_synthetic_usn_v3_buffer(count: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8 + count * 136);
    buf.extend_from_slice(&123_456_789i64.to_le_bytes());
    for i in 0..count {
        let name: Vec<u16> = format!("changed_v3_entry_{i:06}.rs")
            .encode_utf16()
            .collect();
        let name_bytes = name.len() * 2;
        let rec_len = (76 + name_bytes + 7) & !7;
        let start = buf.len();
        buf.resize(start + rec_len, 0);
        write_u32_le(&mut buf, start, rec_len as u32);
        write_u16_le(&mut buf, start + 4, 3); // major 3
        write_u16_le(&mut buf, start + 6, 0);
        write_u64_le(&mut buf, start + 8, 1000 + i as u64);
        write_u64_le(&mut buf, start + 24, 5);
        write_u64_le(&mut buf, start + 40, 10_000 + i as u64 * 96);
        write_u64_le(&mut buf, start + 48, 134_100_000_000_000_000);
        write_u32_le(&mut buf, start + 56, 0x0000_0100);
        write_u32_le(&mut buf, start + 68, 0x20);
        write_u16_le(&mut buf, start + 72, name_bytes as u16);
        write_u16_le(&mut buf, start + 74, 76);
        for (j, &u) in name.iter().enumerate() {
            write_u16_le(&mut buf, start + 76 + j * 2, u);
        }
    }
    buf
}

#[test]
#[ignore]
fn bench_ntfs_mft_and_usn_throughput() {
    const MFT_RECORDS: usize = 100_000;
    let mut mft_template = Vec::with_capacity(MFT_RECORDS * 1024);
    for i in 0..MFT_RECORDS {
        mft_template.extend_from_slice(&build_synthetic_mft_record(i));
    }
    let mft_mb = mft_template.len() as f64 / (1024.0 * 1024.0);

    let mut mft_ms = Vec::with_capacity(7);
    let mut mft_work = mft_template.clone();
    for _ in 0..7 {
        mft_work.copy_from_slice(&mft_template);
        let t = Instant::now();
        let mut parsed_count = 0usize;
        let mut checksum = 0u64;
        for chunk in mft_work.as_chunks_mut::<1024>().0 {
            if apply_fixup_and_validate(chunk, 512) == FixupResult::Ok
                && let Some(parsed) = parse_mft_attributes(chunk)
            {
                parsed_count += 1;
                checksum = checksum.wrapping_add(parsed.size_bytes + parsed.file_name.len() as u64);
            }
        }
        assert_eq!(parsed_count, MFT_RECORDS);
        assert!(checksum > 0);
        mft_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let mft_med = median(&mut mft_ms);
    println!(
        "BENCH_METRIC track=B name=ntfs_mft_parse_100k median_ms={mft_med:.2} mb_per_sec={:.1} recs_per_sec={:.0}",
        mft_mb / (mft_med / 1000.0),
        MFT_RECORDS as f64 / (mft_med / 1000.0)
    );

    // USN V2 (owned)
    const USN_RECORDS: usize = 100_000;
    let usn_v2 = build_synthetic_usn_v2_buffer(USN_RECORDS);
    let usn_v2_mb = usn_v2.len() as f64 / (1024.0 * 1024.0);
    let mut v2_ms = Vec::with_capacity(7);
    for _ in 0..7 {
        let t = Instant::now();
        let decoded = decode_usn_buffer(black_box(&usn_v2)).expect("decode v2");
        assert_eq!(decoded.records.len(), USN_RECORDS);
        v2_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let v2_med = median(&mut v2_ms);
    println!(
        "BENCH_METRIC track=B name=ntfs_usn_v2_decode_100k median_ms={v2_med:.2} mb_per_sec={:.1} recs_per_sec={:.0}",
        usn_v2_mb / (v2_med / 1000.0),
        USN_RECORDS as f64 / (v2_med / 1000.0)
    );

    // USN V2 (zero-alloc view)
    let mut v2_view_ms = Vec::with_capacity(7);
    for _ in 0..7 {
        let t = Instant::now();
        let mut count = 0usize;
        let mut checksum = 0u64;
        let next_usn = for_each_usn_record_view(black_box(&usn_v2), |view| {
            count += 1;
            checksum = checksum.wrapping_add(
                view.usn ^ view.file_reference_number ^ (view.file_name_bytes.len() as u64),
            );
        })
        .expect("decode v2 view");
        assert_eq!(count, USN_RECORDS);
        assert_eq!(next_usn, 123_456_789);
        assert!(black_box(checksum) > 0);
        v2_view_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let v2_view_med = median(&mut v2_view_ms);
    println!(
        "BENCH_METRIC track=B name=ntfs_usn_v2_view_decode_100k median_ms={v2_view_med:.2} mb_per_sec={:.1} recs_per_sec={:.0}",
        usn_v2_mb / (v2_view_med / 1000.0),
        USN_RECORDS as f64 / (v2_view_med / 1000.0)
    );

    // USN V3 (owned)
    let usn_v3 = build_synthetic_usn_v3_buffer(USN_RECORDS);
    let usn_v3_mb = usn_v3.len() as f64 / (1024.0 * 1024.0);
    let mut v3_ms = Vec::with_capacity(7);
    for _ in 0..7 {
        let t = Instant::now();
        let decoded = decode_usn_buffer(black_box(&usn_v3)).expect("decode v3");
        assert_eq!(decoded.records.len(), USN_RECORDS);
        v3_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let v3_med = median(&mut v3_ms);
    println!(
        "BENCH_METRIC track=B name=ntfs_usn_v3_decode_100k median_ms={v3_med:.2} mb_per_sec={:.1} recs_per_sec={:.0}",
        usn_v3_mb / (v3_med / 1000.0),
        USN_RECORDS as f64 / (v3_med / 1000.0)
    );

    // USN V3 (zero-alloc view)
    let mut v3_view_ms = Vec::with_capacity(7);
    for _ in 0..7 {
        let t = Instant::now();
        let mut count = 0usize;
        let mut checksum = 0u64;
        let next_usn = for_each_usn_record_view(black_box(&usn_v3), |view| {
            count += 1;
            checksum = checksum.wrapping_add(
                view.usn ^ view.file_reference_number ^ (view.file_name_bytes.len() as u64),
            );
        })
        .expect("decode v3 view");
        assert_eq!(count, USN_RECORDS);
        assert_eq!(next_usn, 123_456_789);
        assert!(black_box(checksum) > 0);
        v3_view_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let v3_view_med = median(&mut v3_view_ms);
    println!(
        "BENCH_METRIC track=B name=ntfs_usn_v3_view_decode_100k median_ms={v3_view_med:.2} mb_per_sec={:.1} recs_per_sec={:.0}",
        usn_v3_mb / (v3_view_med / 1000.0),
        USN_RECORDS as f64 / (v3_view_med / 1000.0)
    );
}
