//! Canonical wire and shared-memory snapshot golden binary compatibility tests.
//!
//! Every expected byte vector in this suite is constructed directly from the
//! canonical C++ `#pragma pack(push, 1)` specification in
//! `src/protocol/include/ffprotocol/{Frame,Commands,Records,UiProtocol,SnapshotFormat,StorageSnapshotFormat}.h`
//! to guarantee bit-exact little-endian wire interoperability.

use std::collections::BTreeMap;

use ff_protocol::commands::{
    HandshakeAckPayload, HandshakeRequest, JournalId, JournalRecordBatchV3Header,
    K_START_VOLUME_SCAN_LOW_PRIORITY, MessageType, ScanRecordBatchV2Header, StartVolumeScanRequest,
    StartVolumeScanRequestV1, UsnJournalOpenedPayload, VolumeId,
};
use ff_protocol::frame::{
    FRAME_HEADER_SIZE, FrameHeader, FrameValidation, K_CURRENT_STRUCT_VERSION, K_MAX_FRAME_SIZE,
    validate_frame, validate_ui_frame,
};
use ff_protocol::records::{
    K_USN_FIELD_ALLOCATED_SIZE_BYTES, K_USN_FIELD_MASK_ALL, K_USN_FIELD_MASK_V2, MftRecordFixedV1,
    MftRecordFixedV2, UsnDeltaFixedV1, UsnDeltaFixedV2, UsnDeltaFixedV3,
};
use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, K_SNAPSHOT_FORMAT_VERSION, PooledSnapshotDirectoryBuilder,
    SnapshotDirectory, SnapshotDirectoryEntry, SnapshotSharedHeader, is_snapshot_format_compatible,
    parse_snapshot, serialize_pooled_snapshot_to, serialize_snapshot,
    serialized_pooled_snapshot_size,
};
use ff_protocol::storage_snapshot::{
    K_STORAGE_SNAPSHOT_MAGIC, K_STORAGE_SNAPSHOT_VERSION, StorageSnapshotHeader,
    StorageSnapshotNodeFlags, StorageSnapshotNodeWire, StorageSnapshotPayload,
    compute_storage_snapshot_byte_size, parse_storage_snapshot, serialize_storage_snapshot_into,
};
use ff_protocol::ui_protocol::{
    IndexedSearchCandidate, IndexedSearchRequest, IndexedSearchResponse, IndexedSearchStatus,
    UiMessageType, parse_indexed_search_request, parse_indexed_search_response_v2,
    serialize_indexed_search_request, serialize_indexed_search_response_v2,
};
use ff_protocol::version::ProtocolVersion;

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn push_utf16_le(dst: &mut Vec<u8>, s: &str) {
    for unit in s.encode_utf16() {
        dst.extend_from_slice(&unit.to_le_bytes());
    }
}

// ---------------------------------------------------------------------------
// FrameHeader, K_MAX_FRAME_SIZE, MessageType (gap 11), UiMessageType (1..=25)
// ---------------------------------------------------------------------------

#[test]
fn golden_frame_header_and_closed_message_sets() {
    assert_eq!(FRAME_HEADER_SIZE, 8);
    assert_eq!(K_MAX_FRAME_SIZE, 1024 * 1024);

    // FrameHeader: totalLength=0x0001_0208, structVersion=1, messageType=20 (ScanRecordBatchV2)
    let golden_bytes: [u8; 8] = [
        0x08, 0x02, 0x01, 0x00, // totalLength = 0x0001_0208 (LE)
        0x01, 0x00, // structVersion = 1 (LE)
        0x14, 0x00, // messageType = 20 (LE)
    ];
    let hdr = FrameHeader::from_slice(&golden_bytes).expect("decode 8-byte FrameHeader");
    assert_eq!(hdr.total_length, 0x0001_0208);
    assert_eq!(hdr.struct_version, K_CURRENT_STRUCT_VERSION);
    assert_eq!(hdr.message_type, MessageType::ScanRecordBatchV2.to_u16());
    assert_eq!(hdr.to_le_bytes(), golden_bytes);
    assert_eq!(hdr.payload_len(), Some(0x0001_0208 - 8));
    assert_eq!(validate_frame(&hdr), FrameValidation::Valid);

    // Boundary totalLength == K_MAX_FRAME_SIZE accepted, K_MAX_FRAME_SIZE + 1 rejected.
    let max_hdr = FrameHeader::new(K_MAX_FRAME_SIZE, 1, MessageType::Heartbeat.to_u16());
    assert_eq!(validate_frame(&max_hdr), FrameValidation::Valid);
    let over_hdr = FrameHeader::new(K_MAX_FRAME_SIZE + 1, 1, MessageType::Heartbeat.to_u16());
    assert_eq!(
        validate_frame(&over_hdr),
        FrameValidation::RejectedOversizedFrame
    );

    // Closed Engine<->Service MessageType surface: 1..=10 and 12..=23; gap 11 strictly rejected.
    assert_eq!(MessageType::from_u16(0), None);
    assert_eq!(MessageType::from_u16(11), None);
    assert_eq!(MessageType::from_u16(24), None);
    let gap11_hdr = FrameHeader::new(8, 1, 11);
    assert_eq!(
        validate_frame(&gap11_hdr),
        FrameValidation::RejectedUnknownMessageType
    );
    for raw in 1u16..=23 {
        let expected_some = raw != 11;
        assert_eq!(MessageType::from_u16(raw).is_some(), expected_some);
    }

    // Closed UI<->Engine UiMessageType surface: contiguous 1..=25.
    assert_eq!(UiMessageType::from_u16(0), None);
    assert_eq!(UiMessageType::from_u16(26), None);
    for raw in 1u16..=25 {
        let msg = UiMessageType::from_u16(raw).expect("valid UiMessageType");
        assert_eq!(msg.to_u16(), raw);
        let ui_hdr = FrameHeader::new(8, 1, raw);
        assert_eq!(validate_ui_frame(&ui_hdr), FrameValidation::Valid);
    }
    assert_eq!(
        validate_ui_frame(&FrameHeader::new(8, 1, 26)),
        FrameValidation::RejectedUnknownMessageType
    );
}

// ---------------------------------------------------------------------------
// Commands.h & Records.h golden wire layouts
// ---------------------------------------------------------------------------

#[test]
fn golden_commands_payloads_match_cpp_packed_structs() {
    // HandshakeRequest: { ProtocolVersion { major=2, minor=3 } } -> 4 bytes LE
    let hs_golden: [u8; 4] = [0x02, 0x00, 0x03, 0x00];
    let hs = HandshakeRequest {
        client_version: ProtocolVersion::new(2, 3),
    };
    assert_eq!(HandshakeRequest::WIRE_SIZE, 4);
    assert_eq!(hs.to_le_bytes(), hs_golden);
    assert_eq!(HandshakeRequest::decode(&hs_golden), Some(hs));

    // HandshakeAckPayload: { ProtocolVersion { major=2, minor=1 } } -> 4 bytes LE
    let ack_golden: [u8; 4] = [0x02, 0x00, 0x01, 0x00];
    let ack = HandshakeAckPayload {
        negotiated_version: ProtocolVersion::new(2, 1),
    };
    assert_eq!(HandshakeAckPayload::WIRE_SIZE, 4);
    assert_eq!(ack.to_le_bytes(), ack_golden);
    assert_eq!(HandshakeAckPayload::decode(&ack_golden), Some(ack));

    // StartVolumeScanRequest V1 (6 bytes fixed + 3-byte cursor = 9 bytes)
    let scan_v1_golden: [u8; 9] = [
        0x07, 0x00, 0x00, 0x00, // volumeId = 7
        0x03, 0x00, // resumeCursorLengthBytes = 3
        0xAA, 0xBB, 0xCC, // cursor bytes
    ];
    let scan_req = StartVolumeScanRequest {
        volume_id: VolumeId(7),
        flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
        resume_cursor: vec![0xAA, 0xBB, 0xCC],
    };
    assert_eq!(StartVolumeScanRequestV1::WIRE_SIZE, 6);
    assert_eq!(scan_req.encode_v1().as_deref(), Some(&scan_v1_golden[..]));
    let decoded_v1 = StartVolumeScanRequest::decode(&scan_v1_golden).expect("decode V1");
    assert_eq!(decoded_v1.volume_id, VolumeId(7));
    assert_eq!(decoded_v1.flags, 0);
    assert_eq!(decoded_v1.resume_cursor, vec![0xAA, 0xBB, 0xCC]);

    // StartVolumeScanRequest V2 (8 bytes fixed + 3-byte cursor = 11 bytes)
    let scan_v2_golden: [u8; 11] = [
        0x07, 0x00, 0x00, 0x00, // volumeId = 7
        0x03, 0x00, // resumeCursorLengthBytes = 3
        0x01, 0x00, // flags = kStartVolumeScanLowPriority (0x0001)
        0xAA, 0xBB, 0xCC, // cursor bytes
    ];
    assert_eq!(StartVolumeScanRequest::FIXED_WIRE_SIZE, 8);
    assert_eq!(scan_req.encode().as_deref(), Some(&scan_v2_golden[..]));
    assert_eq!(
        StartVolumeScanRequest::decode(&scan_v2_golden),
        Some(scan_req)
    );

    // UsnJournalOpenedPayload (20 bytes: 4B volumeId + 8B journalId + 8B currentUsn)
    let opened_golden: [u8; 20] = [
        0x2A, 0x00, 0x00, 0x00, // volumeId = 42
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // journalId = 0x0102030405060708
        0xF0, 0xDE, 0xBC, 0x9A, 0x78, 0x56, 0x34, 0x12, // currentUsn = 0x123456789ABCDEF0
    ];
    let opened = UsnJournalOpenedPayload {
        volume_id: VolumeId(42),
        journal_id: JournalId(0x0102_0304_0506_0708),
        current_usn: 0x1234_5678_9ABC_DEF0,
    };
    assert_eq!(UsnJournalOpenedPayload::WIRE_SIZE, 20);
    assert_eq!(opened.to_le_bytes(), opened_golden);
    assert_eq!(
        UsnJournalOpenedPayload::decode(&opened_golden),
        Some(opened)
    );

    // ScanRecordBatchV2Header (12 bytes)
    let scan_batch_v2_golden: [u8; 12] = [
        0x03, 0x00, 0x00, 0x00, // volumeId = 3
        0x00, 0x02, 0x00, 0x00, // recordCount = 512
        0x08, 0x00, // resumeCursorLengthBytes = 8
        0x02, 0x00, // recordFormatVersion = 2
    ];
    let scan_batch_v2 = ScanRecordBatchV2Header {
        volume_id: VolumeId(3),
        record_count: 512,
        resume_cursor_len: 8,
        record_format_version: 2,
    };
    assert_eq!(ScanRecordBatchV2Header::WIRE_SIZE, 12);
    assert_eq!(scan_batch_v2.to_le_bytes(), scan_batch_v2_golden);
    assert_eq!(
        ScanRecordBatchV2Header::decode(&scan_batch_v2_golden),
        Some(scan_batch_v2)
    );

    // JournalRecordBatchV3Header (18 bytes)
    let journal_batch_v3_golden: [u8; 18] = [
        0x05, 0x00, 0x00, 0x00, // volumeId = 5
        0x10, 0x00, 0x00, 0x00, // recordCount = 16
        0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // latestUsn = 0x1122334455667788
        0x03, 0x00, // recordFormatVersion = 3
    ];
    let journal_batch_v3 = JournalRecordBatchV3Header {
        volume_id: VolumeId(5),
        record_count: 16,
        latest_usn: 0x1122_3344_5566_7788,
        record_format_version: 3,
    };
    assert_eq!(JournalRecordBatchV3Header::WIRE_SIZE, 18);
    assert_eq!(journal_batch_v3.to_le_bytes(), journal_batch_v3_golden);
    assert_eq!(
        JournalRecordBatchV3Header::decode(&journal_batch_v3_golden),
        Some(journal_batch_v3)
    );

    // Verify Records.h compatibility contract wire sizes match C++ static_asserts.
    assert_eq!(MftRecordFixedV1::WIRE_SIZE, 54);
    assert_eq!(MftRecordFixedV2::WIRE_SIZE, 62);
    assert_eq!(UsnDeltaFixedV1::WIRE_SIZE, 50);
    assert_eq!(UsnDeltaFixedV2::WIRE_SIZE, 78);
    assert_eq!(UsnDeltaFixedV3::WIRE_SIZE, 86);
    assert_eq!(K_USN_FIELD_MASK_V2, 0x7F);
    assert_eq!(K_USN_FIELD_ALLOCATED_SIZE_BYTES, 0x80);
    assert_eq!(K_USN_FIELD_MASK_ALL, 0xFF);
}

// ---------------------------------------------------------------------------
// UiProtocol.h: IndexedSearchRequest & IndexedSearchResultV2 golden vectors
// ---------------------------------------------------------------------------

#[test]
fn golden_indexed_search_request_and_result_v2() {
    // IndexedSearchRequest: 20-byte header + UTF-16LE query ("*.rs") + UTF-16LE scopePath ("D:\\Src")
    let mut req_golden = Vec::new();
    req_golden.extend_from_slice(&0x0000_0000_0000_007Bu64.to_le_bytes()); // requestId = 123
    req_golden.push(1); // scope = 1
    req_golden.push(6); // sortField = 6 (AllocatedSize)
    req_golden.push(1); // descending = true
    req_golden.push(0); // reserved = 0
    req_golden.extend_from_slice(&4u16.to_le_bytes()); // queryLengthChars = 4
    req_golden.extend_from_slice(&6u16.to_le_bytes()); // scopePathLengthChars = 6
    req_golden.extend_from_slice(&500u32.to_le_bytes()); // maxResults = 500
    assert_eq!(req_golden.len(), 20);
    push_utf16_le(&mut req_golden, "*.rs");
    push_utf16_le(&mut req_golden, r"D:\Src");

    let req = IndexedSearchRequest {
        request_id: 123,
        scope: 1,
        sort_field: 6,
        descending: true,
        max_results: 500,
        query: utf16("*.rs"),
        scope_path: utf16(r"D:\Src"),
    };
    let encoded_req = serialize_indexed_search_request(&req).expect("serialize request");
    assert_eq!(encoded_req, req_golden);
    assert_eq!(parse_indexed_search_request(&req_golden), Some(req));

    // IndexedSearchResultV2: 16-byte result header + 2 x (64-byte candidate header + UTF-16LE name + folder)
    let mut resp_golden = Vec::new();
    // Result header (16 bytes)
    resp_golden.extend_from_slice(&123u64.to_le_bytes()); // requestId
    resp_golden.extend_from_slice(&(IndexedSearchStatus::Completed as u16).to_le_bytes()); // status = 1
    resp_golden.push(1); // truncated = true
    resp_golden.push(0); // reserved = 0
    resp_golden.extend_from_slice(&2u32.to_le_bytes()); // count = 2
    assert_eq!(resp_golden.len(), 16);

    // Candidate 0: file with known allocated size (flags = 0x02 | 0x04 = 0x06)
    let c0_start = resp_golden.len();
    resp_golden.extend_from_slice(&6u16.to_le_bytes()); // nameLengthChars ("lib.rs")
    resp_golden.extend_from_slice(&6u16.to_le_bytes()); // folderLengthChars ("D:\\Src")
    resp_golden.push(0x02 | 0x04); // persistentIndexed | allocatedKnown
    resp_golden.extend_from_slice(&[0u8; 3]); // reserved[3]
    resp_golden.extend_from_slice(&7i64.to_le_bytes()); // volumeId
    resp_golden.extend_from_slice(&1001u64.to_le_bytes()); // id
    resp_golden.extend_from_slice(&5u64.to_le_bytes()); // parentId
    resp_golden.extend_from_slice(&3456u64.to_le_bytes()); // sizeBytes
    resp_golden.extend_from_slice(&133_900_000_000_000_000u64.to_le_bytes()); // modifiedTime
    resp_golden.extend_from_slice(&133_800_000_000_000_000u64.to_le_bytes()); // createdTime
    resp_golden.extend_from_slice(&4096u64.to_le_bytes()); // allocatedSizeBytes
    assert_eq!(resp_golden.len() - c0_start, 64);
    push_utf16_le(&mut resp_golden, "lib.rs");
    push_utf16_le(&mut resp_golden, r"D:\Src");

    // Candidate 1: directory with unknown allocated size (flags = 0x01, allocatedSizeBytes = 0)
    let c1_start = resp_golden.len();
    resp_golden.extend_from_slice(&5u16.to_le_bytes()); // nameLengthChars ("tests")
    resp_golden.extend_from_slice(&6u16.to_le_bytes()); // folderLengthChars ("D:\\Src")
    resp_golden.push(0x01); // isDirectory only
    resp_golden.extend_from_slice(&[0u8; 3]); // reserved[3]
    resp_golden.extend_from_slice(&(-2i64).to_le_bytes()); // volumeId (signed i64)
    resp_golden.extend_from_slice(&1002u64.to_le_bytes()); // id
    resp_golden.extend_from_slice(&5u64.to_le_bytes()); // parentId
    resp_golden.extend_from_slice(&0u64.to_le_bytes()); // sizeBytes
    resp_golden.extend_from_slice(&133_900_000_000_000_001u64.to_le_bytes()); // modifiedTime
    resp_golden.extend_from_slice(&133_800_000_000_000_001u64.to_le_bytes()); // createdTime
    resp_golden.extend_from_slice(&0u64.to_le_bytes()); // allocatedSizeBytes = 0 (unknown)
    assert_eq!(resp_golden.len() - c1_start, 64);
    push_utf16_le(&mut resp_golden, "tests");
    push_utf16_le(&mut resp_golden, r"D:\Src");

    let resp = IndexedSearchResponse {
        request_id: 123,
        status: IndexedSearchStatus::Completed,
        truncated: true,
        candidates: vec![
            IndexedSearchCandidate {
                name: utf16("lib.rs"),
                folder: utf16(r"D:\Src"),
                size_bytes: 3456,
                modified_time: 133_900_000_000_000_000,
                is_directory: false,
                created_time: 133_800_000_000_000_000,
                volume_id: 7,
                id: 1001,
                parent_id: 5,
                persistent_indexed: true,
                allocated_size_bytes: 4096,
                allocated_size_known: true,
            },
            IndexedSearchCandidate {
                name: utf16("tests"),
                folder: utf16(r"D:\Src"),
                size_bytes: 0,
                modified_time: 133_900_000_000_000_001,
                is_directory: true,
                created_time: 133_800_000_000_000_001,
                volume_id: -2,
                id: 1002,
                parent_id: 5,
                persistent_indexed: false,
                allocated_size_bytes: 0,
                allocated_size_known: false,
            },
        ],
    };

    let (encoded_resp, truncated) =
        serialize_indexed_search_response_v2(&resp).expect("serialize result v2");
    assert!(truncated);
    assert_eq!(encoded_resp, resp_golden);
    assert_eq!(parse_indexed_search_response_v2(&resp_golden), Some(resp));
}

// ---------------------------------------------------------------------------
// SnapshotFormat.h v3: SnapshotSharedHeader (24B) + pooled golden payload
// ---------------------------------------------------------------------------

#[test]
fn golden_snapshot_shared_header_and_pooled_v3_layout() {
    assert_eq!(K_SNAPSHOT_FORMAT_VERSION, 3);
    assert!(is_snapshot_format_compatible(3));
    assert!(!is_snapshot_format_compatible(2));
    assert!(!is_snapshot_format_compatible(4));
    assert_eq!(SnapshotSharedHeader::WIRE_SIZE, 24);
    assert_eq!(SnapshotSharedHeader::GENERATION_OFFSET, 8);

    // Build expected C++ v3 snapshot payload bytes manually from SnapshotFormat.cpp:
    //   [u32 dirCount=1]
    //   Dir 0: path = "C:\\Work" (7 UTF-16 units)
    //     [u32 pathLen=7][UTF-16LE "C:\\Work"]
    //     WireDirectoryHeader (48B): status=0, volumeRowId=11, dirIdLow=50, dirIdHigh=0,
    //                                parentIdLow=5, parentIdHigh=0, entryCount=2
    //     Entry 0: "alpha.bin" (file, allocatedSizeKnown=true, alloc=8192)
    //     Entry 1: "sub" (dir, allocatedSizeKnown=false, alloc=0)
    let mut payload_golden = Vec::new();
    payload_golden.extend_from_slice(&1u32.to_le_bytes()); // directoryCount = 1

    let dir_path_str = r"C:\Work";
    payload_golden.extend_from_slice(&(dir_path_str.len() as u32).to_le_bytes());
    push_utf16_le(&mut payload_golden, dir_path_str);

    let dir_hdr_start = payload_golden.len();
    payload_golden.extend_from_slice(&(DirectoryEnumerationStatus::Success as u32).to_le_bytes());
    payload_golden.extend_from_slice(&11i64.to_le_bytes()); // volumeRowId
    payload_golden.extend_from_slice(&50u64.to_le_bytes()); // directoryIdLow
    payload_golden.extend_from_slice(&0u64.to_le_bytes()); // directoryIdHigh
    payload_golden.extend_from_slice(&5u64.to_le_bytes()); // parentIdLow
    payload_golden.extend_from_slice(&0u64.to_le_bytes()); // parentIdHigh
    payload_golden.extend_from_slice(&2u32.to_le_bytes()); // entryCount = 2
    assert_eq!(payload_golden.len() - dir_hdr_start, 48);

    // Entry 0 (82B WireEntryHeader + 18B UTF-16LE "alpha.bin")
    let e0_start = payload_golden.len();
    payload_golden.push(0); // isDirectory = false
    payload_golden.extend_from_slice(&5000u64.to_le_bytes()); // sizeBytes
    payload_golden.extend_from_slice(&8192u64.to_le_bytes()); // allocatedSizeBytes
    payload_golden.push(1); // allocatedSizeKnown = true
    payload_golden.extend_from_slice(&0x20u32.to_le_bytes()); // attributes
    payload_golden.extend_from_slice(&1000u64.to_le_bytes()); // creationTime
    payload_golden.extend_from_slice(&2000u64.to_le_bytes()); // lastModifiedTime
    payload_golden.extend_from_slice(&11i64.to_le_bytes()); // volumeRowId
    payload_golden.extend_from_slice(&501u64.to_le_bytes()); // fileIdLow
    payload_golden.extend_from_slice(&0u64.to_le_bytes()); // fileIdHigh
    payload_golden.extend_from_slice(&50u64.to_le_bytes()); // parentIdLow
    payload_golden.extend_from_slice(&0u64.to_le_bytes()); // parentIdHigh
    payload_golden.extend_from_slice(&9u32.to_le_bytes()); // nameLengthChars = 9
    assert_eq!(payload_golden.len() - e0_start, 82);
    push_utf16_le(&mut payload_golden, "alpha.bin");

    // Entry 1 (82B WireEntryHeader + 6B UTF-16LE "sub")
    let e1_start = payload_golden.len();
    payload_golden.push(1); // isDirectory = true
    payload_golden.extend_from_slice(&0u64.to_le_bytes()); // sizeBytes
    payload_golden.extend_from_slice(&0u64.to_le_bytes()); // allocatedSizeBytes (zeroed when unknown)
    payload_golden.push(0); // allocatedSizeKnown = false
    payload_golden.extend_from_slice(&0x10u32.to_le_bytes()); // attributes
    payload_golden.extend_from_slice(&1100u64.to_le_bytes()); // creationTime
    payload_golden.extend_from_slice(&2100u64.to_le_bytes()); // lastModifiedTime
    payload_golden.extend_from_slice(&11i64.to_le_bytes()); // volumeRowId
    payload_golden.extend_from_slice(&502u64.to_le_bytes()); // fileIdLow
    payload_golden.extend_from_slice(&1u64.to_le_bytes()); // fileIdHigh
    payload_golden.extend_from_slice(&50u64.to_le_bytes()); // parentIdLow
    payload_golden.extend_from_slice(&0u64.to_le_bytes()); // parentIdHigh
    payload_golden.extend_from_slice(&3u32.to_le_bytes()); // nameLengthChars = 3
    assert_eq!(payload_golden.len() - e1_start, 82);
    push_utf16_le(&mut payload_golden, "sub");

    // Verify SnapshotSharedHeader golden 24-byte layout
    let shared_hdr_golden: [u8; 24] = [
        0x03,
        0x00,
        0x00,
        0x00, // formatVersion = 3
        0x00,
        0x00,
        0x00,
        0x00, // reserved = 0
        0x42,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00, // generation = 0x42 at byte offset 8
        (payload_golden.len() as u64).to_le_bytes()[0],
        (payload_golden.len() as u64).to_le_bytes()[1],
        (payload_golden.len() as u64).to_le_bytes()[2],
        (payload_golden.len() as u64).to_le_bytes()[3],
        (payload_golden.len() as u64).to_le_bytes()[4],
        (payload_golden.len() as u64).to_le_bytes()[5],
        (payload_golden.len() as u64).to_le_bytes()[6],
        (payload_golden.len() as u64).to_le_bytes()[7],
    ];
    let shared_hdr = SnapshotSharedHeader {
        format_version: K_SNAPSHOT_FORMAT_VERSION,
        reserved: 0,
        generation: 0x42,
        payload_size_bytes: payload_golden.len() as u64,
    };
    assert_eq!(shared_hdr.to_le_bytes(), shared_hdr_golden);
    assert_eq!(
        SnapshotSharedHeader::from_le_bytes(shared_hdr_golden),
        shared_hdr
    );
    assert_eq!(
        u64::from_le_bytes(shared_hdr_golden[8..16].try_into().unwrap()),
        0x42
    );

    // Serialize via PooledSnapshotDirectoryBuilder + serialize_pooled_snapshot_to
    let mut builder = PooledSnapshotDirectoryBuilder::with_capacity(2, 16);
    builder.set_status(DirectoryEnumerationStatus::Success);
    builder.set_identity(11, 50, 0, 5, 0);
    assert!(builder.add_entry(
        &utf16("alpha.bin"),
        false,
        5000,
        8192,
        true,
        0x20,
        1000,
        2000,
        11,
        501,
        0,
        50,
        0,
    ));
    assert!(builder.add_entry(
        &utf16("sub"),
        true,
        0,
        9999, // unknown alloc must be serialized as 0
        false,
        0x10,
        1100,
        2100,
        11,
        502,
        1,
        50,
        0,
    ));

    let mut pooled_map = BTreeMap::new();
    pooled_map.insert(utf16(dir_path_str), builder.build());

    let exact_size = serialized_pooled_snapshot_size(&pooled_map);
    assert_eq!(exact_size, payload_golden.len());

    let mut dest = vec![0xCCu8; exact_size];
    assert!(serialize_pooled_snapshot_to(&pooled_map, &mut dest));
    assert_eq!(dest, payload_golden);

    // Confirm owning serializer produces byte-identical output and parser round-trips cleanly.
    let mut owning_map = BTreeMap::new();
    owning_map.insert(
        utf16(dir_path_str),
        SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            volume_row_id: 11,
            directory_id_low: 50,
            directory_id_high: 0,
            parent_id_low: 5,
            parent_id_high: 0,
            entries: vec![
                SnapshotDirectoryEntry {
                    name: utf16("alpha.bin"),
                    is_directory: false,
                    size_bytes: 5000,
                    allocated_size_bytes: 8192,
                    allocated_size_known: true,
                    attributes: 0x20,
                    creation_time: 1000,
                    last_modified_time: 2000,
                    volume_row_id: 11,
                    file_id_low: 501,
                    file_id_high: 0,
                    parent_id_low: 50,
                    parent_id_high: 0,
                },
                SnapshotDirectoryEntry {
                    name: utf16("sub"),
                    is_directory: true,
                    size_bytes: 0,
                    allocated_size_bytes: 0,
                    allocated_size_known: false,
                    attributes: 0x10,
                    creation_time: 1100,
                    last_modified_time: 2100,
                    volume_row_id: 11,
                    file_id_low: 502,
                    file_id_high: 1,
                    parent_id_low: 50,
                    parent_id_high: 0,
                },
            ],
        },
    );
    assert_eq!(
        serialize_snapshot(&owning_map).as_deref(),
        Some(&payload_golden[..])
    );
    assert_eq!(parse_snapshot(&payload_golden), Some(owning_map));
}

// ---------------------------------------------------------------------------
// StorageSnapshotFormat.h v1: StorageSnapshotHeader (32B) + NodeWire (36B)
// ---------------------------------------------------------------------------

#[test]
fn golden_storage_snapshot_header_and_node_wire_layout() {
    assert_eq!(K_STORAGE_SNAPSHOT_MAGIC, 0x5453_4646);
    assert_eq!(K_STORAGE_SNAPSHOT_MAGIC.to_le_bytes(), *b"FFST");
    assert_eq!(K_STORAGE_SNAPSHOT_VERSION, 1);
    assert_eq!(StorageSnapshotHeader::WIRE_SIZE, 32);
    assert_eq!(StorageSnapshotNodeWire::WIRE_SIZE, 36);

    let root_path_str = r"C:\Root";
    let name_pool_str = "Rootitem.dat"; // "Root" @ 0..4, "item.dat" @ 4..12
    let total_bytes =
        compute_storage_snapshot_byte_size(root_path_str.len(), 2, name_pool_str.len())
            .expect("compute storage snapshot byte size");
    assert_eq!(
        total_bytes,
        32 + (root_path_str.len() as u64) * 2 + 2 * 36 + (name_pool_str.len() as u64) * 2
    );

    let mut golden = Vec::with_capacity(total_bytes as usize);
    // StorageSnapshotHeader (32 bytes)
    golden.extend_from_slice(b"FFST"); // magic = 0x54534646 LE
    golden.extend_from_slice(&1u32.to_le_bytes()); // version = 1
    golden.extend_from_slice(&2u32.to_le_bytes()); // nodeCount = 2
    golden.extend_from_slice(&(name_pool_str.len() as u32).to_le_bytes()); // namePoolChars = 12
    golden.extend_from_slice(&(root_path_str.len() as u32).to_le_bytes()); // rootPathChars = 7
    golden.extend_from_slice(&1u32.to_le_bytes()); // flags = 1 (isPartial = true)
    golden.extend_from_slice(&total_bytes.to_le_bytes()); // payloadBytes
    assert_eq!(golden.len(), 32);

    // rootPath UTF-16LE
    push_utf16_le(&mut golden, root_path_str);

    // Node 0: root directory (36 bytes)
    let n0_start = golden.len();
    golden.extend_from_slice(&u32::MAX.to_le_bytes()); // parentIdx = UINT32_MAX
    golden.extend_from_slice(&0u32.to_le_bytes()); // nameOffset = 0
    golden.extend_from_slice(&4u16.to_le_bytes()); // nameLen = 4 ("Root")
    golden.push(StorageSnapshotNodeFlags::DIR.bits()); // flags = 0x01
    golden.push(0); // reserved = 0
    golden.extend_from_slice(&0u64.to_le_bytes()); // logicalBytes
    golden.extend_from_slice(&0u64.to_le_bytes()); // allocatedBytes
    golden.extend_from_slice(&133_700_000_000_000_000u64.to_le_bytes()); // modifiedTime
    assert_eq!(golden.len() - n0_start, 36);

    // Node 1: child file (36 bytes)
    let n1_start = golden.len();
    golden.extend_from_slice(&0u32.to_le_bytes()); // parentIdx = 0
    golden.extend_from_slice(&4u32.to_le_bytes()); // nameOffset = 4
    golden.extend_from_slice(&8u16.to_le_bytes()); // nameLen = 8 ("item.dat")
    golden.push(
        (StorageSnapshotNodeFlags::ALLOCATED_KNOWN
            | StorageSnapshotNodeFlags::SPARSE_OR_COMPRESSED)
            .bits(),
    ); // flags = 0x04 | 0x10 = 0x14
    golden.push(0); // reserved = 0
    golden.extend_from_slice(&65_536u64.to_le_bytes()); // logicalBytes
    golden.extend_from_slice(&16_384u64.to_le_bytes()); // allocatedBytes
    golden.extend_from_slice(&133_700_000_000_000_999u64.to_le_bytes()); // modifiedTime
    assert_eq!(golden.len() - n1_start, 36);

    // namePool UTF-16LE
    push_utf16_le(&mut golden, name_pool_str);
    assert_eq!(golden.len(), total_bytes as usize);

    let payload = StorageSnapshotPayload {
        root_path: utf16(root_path_str),
        is_partial: true,
        nodes: vec![
            StorageSnapshotNodeWire {
                parent_idx: u32::MAX,
                name_offset: 0,
                name_len: 4,
                flags: StorageSnapshotNodeFlags::DIR.bits(),
                reserved: 0,
                logical_bytes: 0,
                allocated_bytes: 0,
                modified_time: 133_700_000_000_000_000,
            },
            StorageSnapshotNodeWire {
                parent_idx: 0,
                name_offset: 4,
                name_len: 8,
                flags: (StorageSnapshotNodeFlags::ALLOCATED_KNOWN
                    | StorageSnapshotNodeFlags::SPARSE_OR_COMPRESSED)
                    .bits(),
                reserved: 0,
                logical_bytes: 65_536,
                allocated_bytes: 16_384,
                modified_time: 133_700_000_000_000_999,
            },
        ],
        name_pool: utf16(name_pool_str),
    };

    let mut out = vec![0u8; total_bytes as usize];
    assert!(serialize_storage_snapshot_into(&payload, &mut out));
    assert_eq!(out, golden);
    assert_eq!(parse_storage_snapshot(&golden), Some(payload));
}
