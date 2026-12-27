//! Black-box acceptance and regression tests for `ff-protocol`.

use std::collections::BTreeMap;

use ff_protocol::commands::{
    CloseUsnJournalRequest, HandshakeAckPayload, HandshakeRejectPayload, HandshakeRejectReason,
    HandshakeRequest, IncompatibleVersionPayload, JournalId, JournalRecordBatchHeader,
    JournalRecordBatchV2Header, JournalRecordBatchV3Header, JournalResumeInvalidPayload,
    K_KNOWN_START_VOLUME_SCAN_FLAGS, K_MAX_SCAN_CURSOR_LENGTH_BYTES,
    K_START_VOLUME_SCAN_LOW_PRIORITY, MessageType, OpenUsnJournalRequest,
    ScanAttemptStartedPayload, ScanCompletePayload, ScanFailedPayload, ScanRecordBatchHeader,
    ScanRecordBatchV2Header, StartVolumeScanRequest, StartVolumeScanRequestV1,
    StopVolumeScanRequest, UsnJournalOpenedPayload, VolumeId, VolumeInfo, VolumeList,
    are_start_volume_scan_flags_valid, is_scan_cursor_length_valid,
};
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat,
    append_diagnostic_to_path, diagnostic_code_name, export_diagnostic_bundle_from_log,
    hash_path_component, redact_path,
};
use ff_protocol::frame::{
    FRAME_HEADER_SIZE, FrameHeader, FrameValidation, K_CURRENT_STRUCT_VERSION, K_MAX_FRAME_SIZE,
    is_frame_length_valid, validate_frame, validate_ui_frame,
};
use ff_protocol::index_health::{
    IndexCondition, IndexHealth, VolumeIndexConditions, applicable_index_conditions,
    derive_index_health, index_condition_name, index_health_name,
};
use ff_protocol::records::{
    K_MAX_BATCH_RECORD_COUNT, K_MAX_FILE_NAME_LENGTH_CHARS, K_USN_FIELD_ALLOCATED_SIZE_BYTES,
    K_USN_FIELD_CREATION_TIME, K_USN_FIELD_LAST_ACCESS_TIME, K_USN_FIELD_MASK_ALL,
    K_USN_FIELD_MASK_REQUIRED_FOR_V1, K_USN_FIELD_MASK_V2, K_USN_FIELD_MASK_V3, MftRecordFixedV1,
    MftRecordFixedV2, MftRecordV1, MftRecordV2, UsnDeltaFixedV1, UsnDeltaFixedV2, UsnDeltaFixedV3,
    UsnDeltaV1, UsnDeltaV2, UsnDeltaV3, downgrade_usn_delta_v2, downgrade_usn_delta_v3,
    downgrade_usn_delta_v3_to_v1, is_batch_count_plausible, is_file_name_length_valid,
    is_representable_in_usn_v2, parse_mft_batch, parse_mft_batch_v2, parse_usn_delta_batch,
    parse_usn_delta_v2_batch, parse_usn_delta_v3_batch, serialize_mft_batch,
    serialize_mft_batch_v2, serialize_usn_delta_batch, serialize_usn_delta_v2_batch,
    serialize_usn_delta_v3_batch, upgrade_usn_delta_v1, upgrade_usn_delta_v2,
};
use ff_protocol::settings::{
    BrowseViewMode, DensityPreference, DirectoryRule, K_MAX_JSON_DEPTH, K_MAX_SETTINGS_BYTES,
    Settings, ThemePreference, VolumeSetting, is_path_included, load_settings_from_path,
    parse_settings_bytes, save_settings_to_path,
};
use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, K_SNAPSHOT_FORMAT_VERSION, PooledSnapshotDirectoryBuilder,
    SnapshotDirectory, SnapshotDirectoryEntry, SnapshotSharedHeader, is_snapshot_format_compatible,
    parse_snapshot, serialize_pooled_snapshot, serialize_pooled_snapshot_to, serialize_snapshot,
    serialized_pooled_snapshot_size, serialized_snapshot_size,
};
use ff_protocol::storage_snapshot::{
    K_STORAGE_SNAPSHOT_MAGIC, K_STORAGE_SNAPSHOT_MAX_BYTES, K_STORAGE_SNAPSHOT_MAX_NODES,
    K_STORAGE_SNAPSHOT_VERSION, StorageSnapshotHeader, StorageSnapshotNodeFlags,
    StorageSnapshotNodeWire, StorageSnapshotPayload, compute_storage_snapshot_byte_size,
    parse_storage_snapshot, serialize_storage_snapshot_into,
};
use ff_protocol::ui_protocol::{
    CancelIndexedSearchPayload, DirectoryErrorPayload, DirectoryErrorReason, EngineStatusPayload,
    FolderAggregateResultPayload, FolderAggregateResultV2Payload, FolderAggregateStatus,
    ForgetUnavailableVolumePayload, ForgetUnavailableVolumeResultPayload,
    ForgetUnavailableVolumeStatus, IndexedSearchCandidate, IndexedSearchRequest,
    IndexedSearchResponse, IndexedSearchStatus, K_MAX_INDEXED_SEARCH_RESULT_COUNT,
    K_MAX_RELEASE_WATCH_PATHS, NewGenerationPayload, PrivilegedPathStatus,
    ReleaseDirectoryWatchesAckPayload, RequestDirectoryPayload, RequestFolderAggregatePayload,
    RequestStorageSnapshot, SetIndexingPausedPayload, StorageSnapshotReady, StorageSnapshotStatus,
    SubscribeAckPayload, UiMessageType, UnavailableVolumeRecord, VolumeStatusFlags,
    VolumeStatusRecord, decode_unavailable_volumes, decode_volume_status,
    encode_unavailable_volumes, encode_volume_status, parse_indexed_search_request,
    parse_indexed_search_response, parse_indexed_search_response_v2,
    parse_release_directory_watches_request, parse_request_storage_snapshot,
    parse_storage_snapshot_ready, serialize_indexed_search_request,
    serialize_indexed_search_response, serialize_indexed_search_response_v2,
    serialize_release_directory_watches_request, serialize_request_storage_snapshot,
    serialize_storage_snapshot_ready,
};
use ff_protocol::version::{
    K_CURRENT_PROTOCOL_VERSION, ProtocolVersion, is_version_compatible, supports_allocated_size,
    supports_scan_attempt_started, supports_scan_failed,
};
use ff_protocol::windows_path::{
    case_insensitive_path_less, compare_windows_path, is_same_or_descendant_windows_path,
    normalize_windows_path_for_prefix_match, windows_path_equal,
};
use tempfile::TempDir;

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

// ---------------------------------------------------------------------------
// Frame bounds, closed command validation, and version negotiation
// ---------------------------------------------------------------------------

#[test]
fn frame_length_bounds_and_overflow_protection() {
    assert_eq!(FRAME_HEADER_SIZE, 8);
    assert_eq!(K_MAX_FRAME_SIZE, 1024 * 1024);

    assert!(!is_frame_length_valid(0));
    assert!(!is_frame_length_valid(7));
    assert!(is_frame_length_valid(8));
    assert!(is_frame_length_valid(K_MAX_FRAME_SIZE));
    assert!(!is_frame_length_valid(K_MAX_FRAME_SIZE + 1));
    assert!(!is_frame_length_valid(u32::MAX));
    assert!(!is_frame_length_valid(u32::MAX - 7));

    assert_eq!(FrameHeader::new(7, 1, 1).payload_len(), None);
    assert_eq!(FrameHeader::new(8, 1, 1).payload_len(), Some(0));
    assert_eq!(
        FrameHeader::new(K_MAX_FRAME_SIZE, 1, 1).payload_len(),
        Some(K_MAX_FRAME_SIZE as usize - 8)
    );
    assert_eq!(
        FrameHeader::new(K_MAX_FRAME_SIZE + 1, 1, 1).payload_len(),
        None
    );
    assert_eq!(FrameHeader::new(u32::MAX, 1, 1).payload_len(), None);
}

#[test]
fn closed_command_validation_precedence_and_all_22_message_types() {
    let all_22 = [
        (1u16, MessageType::Handshake),
        (2, MessageType::HandshakeAck),
        (3, MessageType::HandshakeReject),
        (4, MessageType::IncompatibleVersion),
        (5, MessageType::EnumerateVolumes),
        (6, MessageType::VolumeList),
        (7, MessageType::StartVolumeScan),
        (8, MessageType::StopVolumeScan),
        (9, MessageType::OpenUsnJournal),
        (10, MessageType::CloseUsnJournal),
        (12, MessageType::Heartbeat),
        (13, MessageType::HeartbeatAck),
        (14, MessageType::ScanRecordBatch),
        (15, MessageType::ScanComplete),
        (16, MessageType::UsnJournalOpened),
        (17, MessageType::JournalRecordBatch),
        (18, MessageType::JournalResumeInvalid),
        (19, MessageType::JournalRecordBatchV2),
        (20, MessageType::ScanRecordBatchV2),
        (21, MessageType::JournalRecordBatchV3),
        (22, MessageType::ScanFailed),
        (23, MessageType::ScanAttemptStarted),
    ];
    assert_eq!(all_22.len(), 22);

    for (raw, expected) in all_22 {
        assert_eq!(MessageType::from_u16(raw), Some(expected));
        assert_eq!(expected.to_u16(), raw);
        let hdr = FrameHeader::new(FRAME_HEADER_SIZE as u32, K_CURRENT_STRUCT_VERSION, raw);
        assert_eq!(validate_frame(&hdr), FrameValidation::Valid);
    }

    // Gap 11, 0, and >= 24 fail closed.
    for bad_type in [0u16, 11, 24, 25, u16::MAX] {
        assert_eq!(MessageType::from_u16(bad_type), None);
        let hdr = FrameHeader::new(FRAME_HEADER_SIZE as u32, K_CURRENT_STRUCT_VERSION, bad_type);
        assert_eq!(
            validate_frame(&hdr),
            FrameValidation::RejectedUnknownMessageType
        );
    }

    // Precedence: Oversized > UnknownMessageType > UnsupportedStructVersion.
    let oversized_and_bad = FrameHeader::new(K_MAX_FRAME_SIZE + 1, 999, 11);
    assert_eq!(
        validate_frame(&oversized_and_bad),
        FrameValidation::RejectedOversizedFrame
    );
    let undersized_and_bad = FrameHeader::new(7, 999, 11);
    assert_eq!(
        validate_frame(&undersized_and_bad),
        FrameValidation::RejectedOversizedFrame
    );
    let unknown_and_bad_struct = FrameHeader::new(FRAME_HEADER_SIZE as u32, 999, 11);
    assert_eq!(
        validate_frame(&unknown_and_bad_struct),
        FrameValidation::RejectedUnknownMessageType
    );
    let bad_struct = FrameHeader::new(
        FRAME_HEADER_SIZE as u32,
        K_CURRENT_STRUCT_VERSION + 1,
        MessageType::Heartbeat.to_u16(),
    );
    assert_eq!(
        validate_frame(&bad_struct),
        FrameValidation::RejectedUnsupportedStructVersion
    );

    // Scan cursor and flag validators.
    assert!(is_scan_cursor_length_valid(0));
    assert!(is_scan_cursor_length_valid(K_MAX_SCAN_CURSOR_LENGTH_BYTES));
    assert!(!is_scan_cursor_length_valid(
        K_MAX_SCAN_CURSOR_LENGTH_BYTES + 1
    ));
    assert!(are_start_volume_scan_flags_valid(0));
    assert!(are_start_volume_scan_flags_valid(
        K_START_VOLUME_SCAN_LOW_PRIORITY
    ));
    assert!(!are_start_volume_scan_flags_valid(
        !K_KNOWN_START_VOLUME_SCAN_FLAGS
    ));
}

#[test]
fn command_payload_round_trips_and_rejections() {
    let hs = HandshakeRequest {
        client_version: K_CURRENT_PROTOCOL_VERSION,
    };
    assert_eq!(HandshakeRequest::decode(&hs.to_le_bytes()), Some(hs));
    assert_eq!(HandshakeRequest::decode(&[1, 2, 3]), None);

    let ack = HandshakeAckPayload {
        negotiated_version: ProtocolVersion::new(2, 2),
    };
    assert_eq!(HandshakeAckPayload::decode(&ack.to_le_bytes()), Some(ack));

    for reason in [
        HandshakeRejectReason::UnverifiedImagePath,
        HandshakeRejectReason::UnverifiedSignature,
        HandshakeRejectReason::NotAuthorizedGroup,
    ] {
        let rej = HandshakeRejectPayload { reason };
        assert_eq!(
            HandshakeRejectPayload::decode(&rej.to_le_bytes()),
            Some(rej)
        );
    }
    assert_eq!(HandshakeRejectPayload::decode(&0u16.to_le_bytes()), None);
    assert_eq!(HandshakeRejectPayload::decode(&4u16.to_le_bytes()), None);

    let inc = IncompatibleVersionPayload {
        server_version: ProtocolVersion::new(2, 3),
    };
    assert_eq!(
        IncompatibleVersionPayload::decode(&inc.to_le_bytes()),
        Some(inc)
    );

    let vl = VolumeList {
        volumes: vec![
            VolumeInfo {
                id: VolumeId(1),
                drive_letter: u16::from(b'C'),
            },
            VolumeInfo {
                id: VolumeId(2),
                drive_letter: u16::from(b'D'),
            },
        ],
    };
    let vl_bytes = vl.encode().expect("encode VolumeList");
    assert_eq!(VolumeList::decode(&vl_bytes), Some(vl));
    assert_eq!(VolumeList::decode(&vl_bytes[..vl_bytes.len() - 1]), None);
    let mut vl_trailing = vl_bytes;
    vl_trailing.push(0);
    assert_eq!(VolumeList::decode(&vl_trailing), None);

    // StartVolumeScan V1 (6B) and V2 (8B)
    let scan = StartVolumeScanRequest {
        volume_id: VolumeId(7),
        flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
        resume_cursor: vec![0x11, 0x22, 0x33],
    };
    let v2_bytes = scan.encode().expect("encode V2 scan");
    assert_eq!(
        StartVolumeScanRequest::decode(&v2_bytes),
        Some(scan.clone())
    );
    let v1_bytes = scan.encode_v1().expect("encode V1 scan");
    assert_eq!(
        v1_bytes.len(),
        StartVolumeScanRequestV1::WIRE_SIZE + scan.resume_cursor.len()
    );
    let decoded_v1 = StartVolumeScanRequest::decode(&v1_bytes).expect("decode V1 scan");
    assert_eq!(decoded_v1.volume_id, VolumeId(7));
    assert_eq!(decoded_v1.flags, 0);
    assert_eq!(decoded_v1.resume_cursor, vec![0x11, 0x22, 0x33]);

    // Reject unknown flags & oversized cursor
    let bad_flags = StartVolumeScanRequest {
        volume_id: VolumeId(1),
        flags: 0x0002,
        resume_cursor: Vec::new(),
    };
    assert_eq!(bad_flags.encode(), None);
    let bad_cursor = StartVolumeScanRequest {
        volume_id: VolumeId(1),
        flags: 0,
        resume_cursor: vec![0u8; usize::from(K_MAX_SCAN_CURSOR_LENGTH_BYTES) + 1],
    };
    assert_eq!(bad_cursor.encode(), None);

    // VolumeId-only payloads & journal/batch headers
    assert_eq!(
        StopVolumeScanRequest::decode(
            &StopVolumeScanRequest {
                volume_id: VolumeId(5)
            }
            .to_le_bytes()
        ),
        Some(StopVolumeScanRequest {
            volume_id: VolumeId(5)
        })
    );
    assert_eq!(
        CloseUsnJournalRequest::decode(
            &CloseUsnJournalRequest {
                volume_id: VolumeId(5)
            }
            .to_le_bytes()
        ),
        Some(CloseUsnJournalRequest {
            volume_id: VolumeId(5)
        })
    );
    assert_eq!(
        ScanCompletePayload::decode(
            &ScanCompletePayload {
                volume_id: VolumeId(5)
            }
            .to_le_bytes()
        ),
        Some(ScanCompletePayload {
            volume_id: VolumeId(5)
        })
    );
    assert_eq!(
        ScanFailedPayload::decode(
            &ScanFailedPayload {
                volume_id: VolumeId(5)
            }
            .to_le_bytes()
        ),
        Some(ScanFailedPayload {
            volume_id: VolumeId(5)
        })
    );
    assert_eq!(
        ScanAttemptStartedPayload::decode(
            &ScanAttemptStartedPayload {
                volume_id: VolumeId(5)
            }
            .to_le_bytes()
        ),
        Some(ScanAttemptStartedPayload {
            volume_id: VolumeId(5)
        })
    );
    assert_eq!(
        JournalResumeInvalidPayload::decode(
            &JournalResumeInvalidPayload {
                volume_id: VolumeId(5)
            }
            .to_le_bytes()
        ),
        Some(JournalResumeInvalidPayload {
            volume_id: VolumeId(5)
        })
    );

    let open_req = OpenUsnJournalRequest {
        volume_id: VolumeId(3),
        resume_usn: 0x1234_5678_9ABC_DEF0,
    };
    assert_eq!(
        OpenUsnJournalRequest::decode(&open_req.to_le_bytes()),
        Some(open_req)
    );
    let opened = UsnJournalOpenedPayload {
        volume_id: VolumeId(3),
        journal_id: JournalId(0xDEAD_BEEF_CAFE_BABE),
        current_usn: 4242,
    };
    assert_eq!(
        UsnJournalOpenedPayload::decode(&opened.to_le_bytes()),
        Some(opened)
    );

    let scan_hdr_v1 = ScanRecordBatchHeader {
        volume_id: VolumeId(1),
        record_count: 100,
        resume_cursor_len: 8,
    };
    assert_eq!(
        ScanRecordBatchHeader::decode(&scan_hdr_v1.to_le_bytes()),
        Some(scan_hdr_v1)
    );
    let scan_hdr_v2 = ScanRecordBatchV2Header {
        volume_id: VolumeId(1),
        record_count: 100,
        resume_cursor_len: 8,
        record_format_version: 2,
    };
    assert_eq!(
        ScanRecordBatchV2Header::decode(&scan_hdr_v2.to_le_bytes()),
        Some(scan_hdr_v2)
    );
    let j_hdr_v1 = JournalRecordBatchHeader {
        volume_id: VolumeId(1),
        record_count: 5,
        latest_usn: 9999,
    };
    assert_eq!(
        JournalRecordBatchHeader::decode(&j_hdr_v1.to_le_bytes()),
        Some(j_hdr_v1)
    );
    let j_hdr_v2 = JournalRecordBatchV2Header {
        volume_id: VolumeId(1),
        record_count: 5,
        latest_usn: 9999,
        record_format_version: 2,
    };
    assert_eq!(
        JournalRecordBatchV3Header::decode(&j_hdr_v2.to_le_bytes()),
        Some(j_hdr_v2)
    );
}

#[test]
fn version_overlap_window_wrap_guard_and_capability_gates() {
    assert!(is_version_compatible(
        ProtocolVersion::new(2, 3),
        ProtocolVersion::new(2, 0)
    ));
    assert!(is_version_compatible(
        ProtocolVersion::new(2, 3),
        ProtocolVersion::new(2, 99)
    ));
    assert!(is_version_compatible(
        ProtocolVersion::new(2, 3),
        ProtocolVersion::new(1, 0)
    ));
    assert!(is_version_compatible(
        ProtocolVersion::new(2, 3),
        ProtocolVersion::new(1, 9)
    ));
    assert!(!is_version_compatible(
        ProtocolVersion::new(3, 0),
        ProtocolVersion::new(1, 0)
    ));
    assert!(!is_version_compatible(
        ProtocolVersion::new(2, 3),
        ProtocolVersion::new(3, 0)
    ));
    // u16::MAX wrap guard
    assert!(!is_version_compatible(
        ProtocolVersion::new(0, 0),
        ProtocolVersion::new(u16::MAX, 0)
    ));

    assert!(!supports_allocated_size(ProtocolVersion::new(1, 9)));
    assert!(!supports_allocated_size(ProtocolVersion::new(2, 0)));
    assert!(supports_allocated_size(ProtocolVersion::new(2, 1)));
    assert!(supports_allocated_size(ProtocolVersion::new(3, 0)));

    assert!(!supports_scan_failed(ProtocolVersion::new(2, 1)));
    assert!(supports_scan_failed(ProtocolVersion::new(2, 2)));
    assert!(supports_scan_failed(ProtocolVersion::new(2, 3)));

    assert!(!supports_scan_attempt_started(ProtocolVersion::new(2, 2)));
    assert!(supports_scan_attempt_started(ProtocolVersion::new(2, 3)));
    assert!(supports_scan_attempt_started(ProtocolVersion::new(3, 0)));
}

// ---------------------------------------------------------------------------
// MFT / USN wire record batch serialization, parsing, and fail-closed checks
// ---------------------------------------------------------------------------

#[test]
fn mft_v1_and_v2_round_trip_and_invalid_length_drop() {
    let name1 = u16s("report-\u{00E9}.txt");
    let valid = MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: 42,
            parent_file_reference_number: 5,
            creation_time: 100,
            last_modified_time: 200,
            last_access_time: 300,
            size_bytes: 12345,
            allocated_size_bytes: 16384,
            file_attributes: 0x20,
            file_name_length_chars: name1.len() as u16,
        },
        file_name: name1.clone(),
    };
    let max_len = MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: 43,
            parent_file_reference_number: 5,
            allocated_size_bytes: 0,
            file_name_length_chars: K_MAX_FILE_NAME_LENGTH_CHARS,
            ..Default::default()
        },
        file_name: vec![u16::from(b'a'); K_MAX_FILE_NAME_LENGTH_CHARS as usize],
    };
    let invalid_empty = MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: 44,
            file_name_length_chars: 0,
            ..Default::default()
        },
        file_name: Vec::new(),
    };
    let invalid_mismatch = MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: 45,
            file_name_length_chars: 4,
            ..Default::default()
        },
        file_name: u16s("abc"),
    };

    let (bytes, count) = serialize_mft_batch_v2(&[valid, invalid_empty, max_len, invalid_mismatch]);
    assert_eq!(count, 2);

    let parsed = parse_mft_batch_v2(&bytes, count).expect("valid MFT V2 batch");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].fixed.file_reference_number, 42);
    assert_eq!(parsed[0].fixed.allocated_size_bytes, 16384);
    assert_eq!(parsed[0].file_name, name1);
    assert_eq!(parsed[1].fixed.file_reference_number, 43);
    assert_eq!(parsed[1].fixed.allocated_size_bytes, 0);
    assert_eq!(
        parsed[1].file_name.len(),
        K_MAX_FILE_NAME_LENGTH_CHARS as usize
    );

    // MFT V1 round-trip
    let v1 = MftRecordV1 {
        fixed: MftRecordFixedV1 {
            file_reference_number: 100,
            parent_file_reference_number: 5,
            creation_time: 1,
            last_modified_time: 2,
            last_access_time: 3,
            size_bytes: 999,
            file_attributes: 0x20,
            file_name_length_chars: 6,
        },
        file_name: u16s("v1.txt"),
    };
    let (v1_bytes, v1_count) = serialize_mft_batch(std::slice::from_ref(&v1));
    assert_eq!(v1_count, 1);
    assert_eq!(parse_mft_batch(&v1_bytes, 1), Some(vec![v1]));
}

#[test]
fn reject_malformed_mft_and_usn_batches_fail_closed() {
    assert!(!is_file_name_length_valid(0));
    assert!(is_file_name_length_valid(1));
    assert!(is_file_name_length_valid(K_MAX_FILE_NAME_LENGTH_CHARS));
    assert!(!is_file_name_length_valid(K_MAX_FILE_NAME_LENGTH_CHARS + 1));

    // Plausibility rejects count > 8192 and impossible sizes.
    assert!(!is_batch_count_plausible(
        K_MAX_BATCH_RECORD_COUNT + 1,
        K_MAX_FRAME_SIZE as usize,
        MftRecordFixedV1::WIRE_SIZE
    ));
    assert!(!is_batch_count_plausible(
        10,
        MftRecordFixedV1::WIRE_SIZE,
        MftRecordFixedV1::WIRE_SIZE
    ));
    assert!(!is_batch_count_plausible(
        u32::MAX,
        64,
        MftRecordFixedV1::WIRE_SIZE
    ));
    assert!(is_batch_count_plausible(
        K_MAX_BATCH_RECORD_COUNT,
        (K_MAX_BATCH_RECORD_COUNT as usize) * (MftRecordFixedV1::WIRE_SIZE + 2),
        MftRecordFixedV1::WIRE_SIZE
    ));

    // Empty slice with non-zero count rejected.
    assert_eq!(parse_mft_batch(&[], 1), None);
    assert_eq!(parse_mft_batch(&[0u8; 16], 0), None);

    // Build one valid V1 record and mutate it.
    let rec = MftRecordV1 {
        fixed: MftRecordFixedV1 {
            file_reference_number: 7,
            file_name_length_chars: 6,
            ..Default::default()
        },
        file_name: u16s("ok.bin"),
    };
    let (good, count) = serialize_mft_batch(std::slice::from_ref(&rec));
    assert_eq!(count, 1);

    // Truncated by 1 byte -> reject.
    assert_eq!(parse_mft_batch(&good[..good.len() - 1], 1), None);

    // Trailing garbage byte -> reject whole batch.
    let mut with_trailing = good.clone();
    with_trailing.push(0xAA);
    assert_eq!(parse_mft_batch(&with_trailing, 1), None);

    // Out-of-range filename length (0 and 256) with enough trailing padding -> reject, never clamp.
    for bad_len in [0u16, K_MAX_FILE_NAME_LENGTH_CHARS + 1] {
        let mut bad_fixed = rec.fixed;
        bad_fixed.file_name_length_chars = bad_len;
        let mut bad_buf = Vec::new();
        bad_buf.extend_from_slice(&bad_fixed.to_le_bytes());
        bad_buf.resize(MftRecordFixedV1::WIRE_SIZE + usize::from(bad_len) * 2, 0x41);
        assert_eq!(parse_mft_batch(&bad_buf, 1), None);
    }

    // USN V1 round-trip + malformed
    let u1 = UsnDeltaV1 {
        fixed: UsnDeltaFixedV1 {
            usn: 10,
            file_reference_number: 20,
            parent_file_reference_number: 5,
            reason: 0x100,
            timestamp: 777,
            size_bytes: 512,
            file_attributes: 0x20,
            file_name_length_chars: 1,
        },
        file_name: u16s("u"),
    };
    let (u1_bytes, u1_cnt) = serialize_usn_delta_batch(std::slice::from_ref(&u1));
    assert_eq!(u1_cnt, 1);
    assert_eq!(parse_usn_delta_batch(&u1_bytes, 1), Some(vec![u1]));

    // Unknown fieldMask bits in USN V2 and V3 -> reject whole batch.
    let bad_v2 = UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            usn: 1,
            field_mask: K_USN_FIELD_MASK_V2 | K_USN_FIELD_ALLOCATED_SIZE_BYTES,
            file_name_length_chars: 1,
            ..Default::default()
        },
        file_name: u16s("x"),
    };
    let (bad_v2_bytes, bad_v2_cnt) = serialize_usn_delta_v2_batch(&[bad_v2]);
    assert_eq!(bad_v2_cnt, 1);
    assert_eq!(parse_usn_delta_v2_batch(&bad_v2_bytes, 1), None);

    let bad_v3 = UsnDeltaV3 {
        fixed: UsnDeltaFixedV3 {
            usn: 2,
            field_mask: K_USN_FIELD_MASK_V3 | (1u32 << 15),
            file_name_length_chars: 1,
            ..Default::default()
        },
        file_name: u16s("x"),
    };
    let (bad_v3_bytes, bad_v3_cnt) = serialize_usn_delta_v3_batch(&[bad_v3]);
    assert_eq!(bad_v3_cnt, 1);
    assert_eq!(parse_usn_delta_v3_batch(&bad_v3_bytes, 1), None);

    // USN V3 wire invariant: non-zero allocated_size_bytes when ALLOCATED_SIZE_BYTES bit is unset MUST fail closed.
    let bad_v3_alloc = UsnDeltaFixedV3 {
        usn: 3,
        allocated_size_bytes: 4096,
        field_mask: K_USN_FIELD_MASK_V2, // bit 7 unset!
        file_name_length_chars: 1,
        ..Default::default()
    };
    let mut raw_bad_v3 = Vec::new();
    raw_bad_v3.extend_from_slice(&bad_v3_alloc.to_le_bytes());
    raw_bad_v3.extend_from_slice(&u16::from(b'x').to_le_bytes());
    assert_eq!(parse_usn_delta_v3_batch(&raw_bad_v3, 1), None);

    // Valid USN V2 and V3 round-trips
    let good_v2 = UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            usn: 55,
            file_reference_number: 66,
            parent_file_reference_number: 5,
            field_mask: K_USN_FIELD_MASK_V2,
            file_name_length_chars: 5,
            ..Default::default()
        },
        file_name: u16s("a.txt"),
    };
    let (gv2_bytes, gv2_cnt) = serialize_usn_delta_v2_batch(std::slice::from_ref(&good_v2));
    assert_eq!(gv2_cnt, 1);
    assert_eq!(parse_usn_delta_v2_batch(&gv2_bytes, 1), Some(vec![good_v2]));

    let good_v3 = UsnDeltaV3 {
        fixed: UsnDeltaFixedV3 {
            usn: 56,
            file_reference_number: 67,
            parent_file_reference_number: 5,
            allocated_size_bytes: 8192,
            field_mask: K_USN_FIELD_MASK_ALL,
            file_name_length_chars: 5,
            ..Default::default()
        },
        file_name: u16s("b.txt"),
    };
    let (gv3_bytes, gv3_cnt) = serialize_usn_delta_v3_batch(std::slice::from_ref(&good_v3));
    assert_eq!(gv3_cnt, 1);
    assert_eq!(parse_usn_delta_v3_batch(&gv3_bytes, 1), Some(vec![good_v3]));
}

#[test]
fn usn_upgrade_and_downgrade_preserve_absence_semantics() {
    let v1 = UsnDeltaV1 {
        fixed: UsnDeltaFixedV1 {
            usn: 900,
            file_reference_number: 10,
            parent_file_reference_number: 5,
            reason: 0x100,
            timestamp: 555,
            size_bytes: 0,
            file_attributes: 0x20,
            file_name_length_chars: 8,
        },
        file_name: u16s("zero.dat"),
    };

    let v2 = upgrade_usn_delta_v1(&v1);
    assert_eq!(v2.fixed.field_mask, K_USN_FIELD_MASK_REQUIRED_FOR_V1);
    assert_eq!(v2.fixed.field_mask & K_USN_FIELD_CREATION_TIME, 0);
    assert_eq!(v2.fixed.field_mask & K_USN_FIELD_LAST_ACCESS_TIME, 0);

    let v3 = upgrade_usn_delta_v2(&v2);
    assert_eq!(v3.fixed.field_mask & K_USN_FIELD_ALLOCATED_SIZE_BYTES, 0);
    assert!(is_representable_in_usn_v2(&v3));

    let mut v3_with_alloc = v3;
    v3_with_alloc.fixed.field_mask |= K_USN_FIELD_ALLOCATED_SIZE_BYTES;
    v3_with_alloc.fixed.allocated_size_bytes = 4096;
    assert!(!is_representable_in_usn_v2(&v3_with_alloc));

    let downgraded = downgrade_usn_delta_v3(&v3_with_alloc);
    assert_eq!(
        downgraded.fixed.field_mask & K_USN_FIELD_ALLOCATED_SIZE_BYTES,
        0
    );
    assert_eq!(downgraded.fixed.usn, 900);

    let v1_back = downgrade_usn_delta_v2(&downgraded);
    assert_eq!(v1_back, v1);
    let v1_direct = downgrade_usn_delta_v3_to_v1(&v3_with_alloc);
    assert_eq!(v1_direct, v1);
}

// ---------------------------------------------------------------------------
// UI control protocol: all 25 UiMessageTypes, search, storage snapshot
// ---------------------------------------------------------------------------

#[test]
fn all_25_ui_message_types_and_frame_validation() {
    let expected = [
        (1u16, UiMessageType::Subscribe),
        (2, UiMessageType::SubscribeAck),
        (3, UiMessageType::RequestDirectory),
        (4, UiMessageType::DirectoryError),
        (5, UiMessageType::NewGeneration),
        (6, UiMessageType::EngineStatus),
        (7, UiMessageType::ReloadIndexingConfig),
        (8, UiMessageType::RequestUnavailableVolumes),
        (9, UiMessageType::UnavailableVolumes),
        (10, UiMessageType::ForgetUnavailableVolume),
        (11, UiMessageType::ForgetUnavailableVolumeResult),
        (12, UiMessageType::RequestFolderAggregate),
        (13, UiMessageType::FolderAggregateResult),
        (14, UiMessageType::RequestVolumeStatus),
        (15, UiMessageType::VolumeStatus),
        (16, UiMessageType::SetIndexingPaused),
        (17, UiMessageType::RequestIndexedSearch),
        (18, UiMessageType::IndexedSearchResult),
        (19, UiMessageType::CancelIndexedSearch),
        (20, UiMessageType::FolderAggregateResultV2),
        (21, UiMessageType::IndexedSearchResultV2),
        (22, UiMessageType::ReleaseDirectoryWatches),
        (23, UiMessageType::ReleaseDirectoryWatchesAck),
        (24, UiMessageType::RequestStorageSnapshot),
        (25, UiMessageType::StorageSnapshotReady),
    ];
    assert_eq!(expected.len(), 25);

    for (raw, variant) in expected {
        assert_eq!(UiMessageType::from_u16(raw), Some(variant));
        assert_eq!(variant.to_u16(), raw);
        let hdr = FrameHeader::new(FRAME_HEADER_SIZE as u32, K_CURRENT_STRUCT_VERSION, raw);
        assert_eq!(validate_ui_frame(&hdr), FrameValidation::Valid);
    }

    for bad in [0u16, 26, u16::MAX] {
        assert_eq!(UiMessageType::from_u16(bad), None);
        assert_eq!(
            validate_ui_frame(&FrameHeader::new(
                FRAME_HEADER_SIZE as u32,
                K_CURRENT_STRUCT_VERSION,
                bad
            )),
            FrameValidation::RejectedUnknownMessageType
        );
    }

    assert_eq!(
        validate_ui_frame(&FrameHeader::new(
            K_MAX_FRAME_SIZE + 1,
            K_CURRENT_STRUCT_VERSION,
            1
        )),
        FrameValidation::RejectedOversizedFrame
    );
    assert_eq!(
        validate_ui_frame(&FrameHeader::new(FRAME_HEADER_SIZE as u32, 2, 1)),
        FrameValidation::RejectedUnsupportedStructVersion
    );
}

#[test]
fn ui_control_payload_round_trips() {
    let sub_ack = SubscribeAckPayload {
        generation_id: 7,
        section_name: u16s(r"Local\FastFiles.IndexSnapshot.1.7"),
    };
    let bytes = sub_ack.encode().expect("encode SubscribeAck");
    assert_eq!(SubscribeAckPayload::decode(&bytes), Some(sub_ack));

    let req_dir = RequestDirectoryPayload {
        path: u16s(r"C:\Windows\System32"),
    };
    let bytes = req_dir.encode().expect("encode RequestDirectory");
    assert_eq!(RequestDirectoryPayload::decode(&bytes), Some(req_dir));

    let dir_err = DirectoryErrorPayload {
        reason: DirectoryErrorReason::AccessDenied,
        path: u16s(r"C:\System Volume Information"),
    };
    let bytes = dir_err.encode().expect("encode DirectoryError");
    assert_eq!(DirectoryErrorPayload::decode(&bytes), Some(dir_err));

    let new_gen = NewGenerationPayload { generation_id: 99 };
    assert_eq!(
        NewGenerationPayload::decode(&new_gen.to_le_bytes()),
        Some(new_gen)
    );

    let eng = EngineStatusPayload {
        status: PrivilegedPathStatus::Active,
    };
    assert_eq!(EngineStatusPayload::decode(&eng.to_le_bytes()), Some(eng));

    let unavail = vec![UnavailableVolumeRecord {
        volume_row_id: 4,
        volume_guid: [0x11; 16],
        serial_number: 0x1234_5678,
        entry_count: 500_000,
    }];
    let u_bytes = encode_unavailable_volumes(&unavail).expect("encode unavailable");
    assert_eq!(decode_unavailable_volumes(&u_bytes), Some(unavail));

    let forget = ForgetUnavailableVolumePayload { volume_row_id: 4 };
    assert_eq!(
        ForgetUnavailableVolumePayload::decode(&forget.to_le_bytes()),
        Some(forget)
    );
    let forget_res = ForgetUnavailableVolumeResultPayload {
        volume_row_id: 4,
        status: ForgetUnavailableVolumeStatus::Removed,
    };
    assert_eq!(
        ForgetUnavailableVolumeResultPayload::decode(&forget_res.to_le_bytes()),
        Some(forget_res)
    );

    let agg_req = RequestFolderAggregatePayload {
        request_id: 12,
        volume_row_id: 1,
        parent_frn_low: 5,
        parent_frn_high: 0,
    };
    assert_eq!(
        RequestFolderAggregatePayload::decode(&agg_req.to_le_bytes()),
        Some(agg_req)
    );

    let agg_v1 = FolderAggregateResultPayload {
        request_id: 12,
        status: FolderAggregateStatus::Resolved,
        item_count: 42,
        total_size_bytes: 1_000_000,
    };
    assert_eq!(
        FolderAggregateResultPayload::decode(&agg_v1.to_le_bytes()),
        Some(agg_v1)
    );

    let agg_v2 = FolderAggregateResultV2Payload {
        request_id: 12,
        status: FolderAggregateStatus::Resolved,
        item_count: 42,
        total_size_bytes: 1_000_000,
        total_allocated_size_bytes: 1_048_576,
        allocated_bytes_known_count: 40,
        allocated_bytes_total_count: 42,
    };
    assert_eq!(
        FolderAggregateResultV2Payload::decode(&agg_v2.to_le_bytes()),
        Some(agg_v2)
    );

    let vol_status = vec![VolumeStatusRecord {
        drive_letter: b'C',
        flags: (VolumeStatusFlags::REACHABLE | VolumeStatusFlags::SCANNING).bits(),
    }];
    let vs_bytes = encode_volume_status(&vol_status).expect("encode volume status");
    assert_eq!(decode_volume_status(&vs_bytes), Some(vol_status));

    let pause = SetIndexingPausedPayload {
        scope: 1,
        paused: true,
    };
    assert_eq!(
        SetIndexingPausedPayload::decode(&pause.to_le_bytes()),
        Some(pause)
    );
    assert_eq!(SetIndexingPausedPayload::decode(&[1, 2]), None);

    let cancel = CancelIndexedSearchPayload { request_id: 88 };
    assert_eq!(
        CancelIndexedSearchPayload::decode(&cancel.to_le_bytes()),
        Some(cancel)
    );

    let ack_watch = ReleaseDirectoryWatchesAckPayload {
        request_id: 42,
        released_count: 2,
    };
    assert_eq!(
        ReleaseDirectoryWatchesAckPayload::decode(&ack_watch.to_le_bytes()),
        Some(ack_watch)
    );
}

#[test]
fn ui_indexed_search_request_response_v1_v2_and_watch_release() {
    let req = IndexedSearchRequest {
        request_id: 77,
        scope: 1,
        sort_field: 6,
        descending: true,
        max_results: 250,
        query: u16s("ext:cpp size:>1kb"),
        scope_path: u16s(r"D:\Work\FastFiles"),
    };
    let req_bytes = serialize_indexed_search_request(&req).expect("serialize search req");
    assert_eq!(parse_indexed_search_request(&req_bytes), Some(req));

    // Reject invalid sort_field (>6), invalid scope (>3), request_id == 0, trailing bytes.
    let mut bad_sort = req_bytes.clone();
    bad_sort[9] = 7;
    assert_eq!(parse_indexed_search_request(&bad_sort), None);

    let mut bad_scope = req_bytes.clone();
    bad_scope[8] = 4;
    assert_eq!(parse_indexed_search_request(&bad_scope), None);

    let mut bad_id = req_bytes.clone();
    bad_id[0..8].copy_from_slice(&0u64.to_le_bytes());
    assert_eq!(parse_indexed_search_request(&bad_id), None);

    let mut trailing = req_bytes;
    trailing.push(0);
    assert_eq!(parse_indexed_search_request(&trailing), None);

    let resp = IndexedSearchResponse {
        request_id: 9,
        status: IndexedSearchStatus::Completed,
        truncated: false,
        candidates: vec![
            IndexedSearchCandidate {
                name: u16s("known_zero.bin"),
                folder: u16s(r"C:\Data"),
                size_bytes: 0,
                allocated_size_bytes: 0,
                allocated_size_known: true,
                volume_id: 1,
                id: 101,
                ..Default::default()
            },
            IndexedSearchCandidate {
                name: u16s("unknown_alloc.bin"),
                folder: u16s(r"C:\Data"),
                size_bytes: 512,
                allocated_size_bytes: 9999, // must be zeroed on wire when unknown
                allocated_size_known: false,
                volume_id: 1,
                id: 102,
                ..Default::default()
            },
        ],
    };

    let (v2_bytes, trunc_v2) =
        serialize_indexed_search_response_v2(&resp).expect("serialize search resp v2");
    assert!(!trunc_v2);
    let parsed_v2 = parse_indexed_search_response_v2(&v2_bytes).expect("parse search resp v2");
    assert_eq!(parsed_v2.candidates.len(), 2);
    assert!(parsed_v2.candidates[0].allocated_size_known);
    assert_eq!(parsed_v2.candidates[0].allocated_size_bytes, 0);
    assert!(!parsed_v2.candidates[1].allocated_size_known);
    assert_eq!(parsed_v2.candidates[1].allocated_size_bytes, 0);

    // Mutate V2 wire bytes so candidate 0 has allocated_size_known flag unset (clear bit 2)
    // while allocated_size_bytes != 0 -> MUST fail closed.
    let mut bad_v2_alloc = v2_bytes;
    // Candidate 0 begins at offset 16; flags byte is at +4, allocated_size_bytes at +56..+64.
    bad_v2_alloc[16 + 4] &= !0x04;
    bad_v2_alloc[16 + 56..16 + 64].copy_from_slice(&4096u64.to_le_bytes());
    assert_eq!(parse_indexed_search_response_v2(&bad_v2_alloc), None);

    let (v1_bytes, _) = serialize_indexed_search_response(&resp).expect("serialize search resp v1");
    let parsed_v1 = parse_indexed_search_response(&v1_bytes).expect("parse search resp v1");
    assert_eq!(parsed_v1.candidates.len(), 2);
    assert!(!parsed_v1.candidates[0].allocated_size_known);

    // Over-limit result count rejected
    let mut too_many = resp;
    too_many.candidates = vec![
        IndexedSearchCandidate {
            name: u16s("a"),
            ..Default::default()
        };
        (K_MAX_INDEXED_SEARCH_RESULT_COUNT as usize) + 1
    ];
    assert_eq!(serialize_indexed_search_response_v2(&too_many), None);

    // ReleaseDirectoryWatches round-trip and trailing byte rejection
    let paths = vec![u16s(r"C:\Alpha"), u16s(r"D:\Beta\Gamma")];
    let watch_bytes =
        serialize_release_directory_watches_request(42, &paths).expect("serialize watch release");
    let parsed_watch =
        parse_release_directory_watches_request(&watch_bytes).expect("parse watch release");
    assert_eq!(parsed_watch.request_id, 42);
    assert_eq!(parsed_watch.paths, paths);

    let mut bad_watch = watch_bytes;
    bad_watch.push(1);
    assert_eq!(parse_release_directory_watches_request(&bad_watch), None);

    let over_paths = vec![u16s("x"); (K_MAX_RELEASE_WATCH_PATHS as usize) + 1];
    assert_eq!(
        serialize_release_directory_watches_request(1, &over_paths),
        None
    );
}

#[test]
fn storage_snapshot_request_and_ready_round_trip_and_rejections() {
    let req = RequestStorageSnapshot {
        request_id: 901,
        scope_path: u16s(r"C:\Users\Alice\Projects"),
    };
    let req_bytes = serialize_request_storage_snapshot(&req).expect("serialize req");
    assert_eq!(parse_request_storage_snapshot(&req_bytes), Some(req));

    assert_eq!(
        serialize_request_storage_snapshot(&RequestStorageSnapshot {
            request_id: 0,
            scope_path: u16s(r"C:\")
        }),
        None
    );
    assert_eq!(
        serialize_request_storage_snapshot(&RequestStorageSnapshot {
            request_id: 1,
            scope_path: Vec::new()
        }),
        None
    );
    let mut req_trailing = req_bytes.clone();
    req_trailing.push(0);
    assert_eq!(parse_request_storage_snapshot(&req_trailing), None);
    assert_eq!(
        parse_request_storage_snapshot(&req_bytes[..req_bytes.len() - 1]),
        None
    );
    let mut req_zero_id = req_bytes;
    req_zero_id[0..8].copy_from_slice(&0u64.to_le_bytes());
    assert_eq!(parse_request_storage_snapshot(&req_zero_id), None);

    // Ready, NotIndexed, Failed round-trips
    let ready = StorageSnapshotReady {
        request_id: 901,
        status: StorageSnapshotStatus::Ready,
        payload_bytes: 65536,
        section_name: u16s(r"Local\FastFiles.StorageSnapshot.1.inst.42"),
    };
    let ready_bytes = serialize_storage_snapshot_ready(&ready).expect("serialize ready");
    assert_eq!(parse_storage_snapshot_ready(&ready_bytes), Some(ready));

    let ni_bytes = serialize_storage_snapshot_ready(&StorageSnapshotReady {
        request_id: 902,
        status: StorageSnapshotStatus::NotIndexed,
        payload_bytes: 0,
        section_name: Vec::new(),
    })
    .expect("serialize not indexed");
    let parsed_ni = parse_storage_snapshot_ready(&ni_bytes).expect("parse not indexed");
    assert_eq!(parsed_ni.request_id, 902);
    assert_eq!(parsed_ni.status, StorageSnapshotStatus::NotIndexed);
    assert_eq!(parsed_ni.payload_bytes, 0);
    assert!(parsed_ni.section_name.is_empty());

    let failed_bytes = serialize_storage_snapshot_ready(&StorageSnapshotReady {
        request_id: 903,
        status: StorageSnapshotStatus::Failed,
        payload_bytes: 0,
        section_name: Vec::new(),
    })
    .expect("serialize failed");
    assert_eq!(
        parse_storage_snapshot_ready(&failed_bytes)
            .expect("parse failed")
            .status,
        StorageSnapshotStatus::Failed
    );

    // Rejections
    let mut ready_trailing = ready_bytes.clone();
    ready_trailing.push(0xFF);
    assert_eq!(parse_storage_snapshot_ready(&ready_trailing), None);
    assert_eq!(
        parse_storage_snapshot_ready(&ready_bytes[..ready_bytes.len() - 1]),
        None
    );

    let mut bad_status = ready_bytes.clone();
    bad_status[8..10].copy_from_slice(&99u16.to_le_bytes());
    assert_eq!(parse_storage_snapshot_ready(&bad_status), None);

    let mut zero_payload = ready_bytes.clone();
    zero_payload[12..20].copy_from_slice(&0u64.to_le_bytes());
    assert_eq!(parse_storage_snapshot_ready(&zero_payload), None);

    let mut huge_payload = ready_bytes;
    huge_payload[12..20].copy_from_slice(&(K_STORAGE_SNAPSHOT_MAX_BYTES + 1).to_le_bytes());
    assert_eq!(parse_storage_snapshot_ready(&huge_payload), None);

    let mut bad_ni = ni_bytes;
    bad_ni[12..20].copy_from_slice(&128u64.to_le_bytes());
    assert_eq!(parse_storage_snapshot_ready(&bad_ni), None);

    assert_eq!(
        serialize_storage_snapshot_ready(&StorageSnapshotReady {
            request_id: 1,
            status: StorageSnapshotStatus::Ready,
            payload_bytes: 0,
            section_name: u16s(r"Local\X"),
        }),
        None
    );
    assert_eq!(
        serialize_storage_snapshot_ready(&StorageSnapshotReady {
            request_id: 1,
            status: StorageSnapshotStatus::Ready,
            payload_bytes: 128,
            section_name: Vec::new(),
        }),
        None
    );
    assert_eq!(
        serialize_storage_snapshot_ready(&StorageSnapshotReady {
            request_id: 1,
            status: StorageSnapshotStatus::Ready,
            payload_bytes: K_STORAGE_SNAPSHOT_MAX_BYTES + 1,
            section_name: u16s(r"Local\X"),
        }),
        None
    );
}

// ---------------------------------------------------------------------------
// StorageSnapshot v1 & SnapshotFormat v3
// ---------------------------------------------------------------------------

#[test]
fn storage_snapshot_v1_round_trip_overflow_and_fail_closed_rejections() {
    assert_eq!(StorageSnapshotHeader::WIRE_SIZE, 32);
    assert_eq!(StorageSnapshotNodeWire::WIRE_SIZE, 36);
    assert_eq!(K_STORAGE_SNAPSHOT_MAGIC, 0x5453_4646);
    assert_eq!(K_STORAGE_SNAPSHOT_VERSION, 1);

    // Overflow & >256 MiB rejection
    assert_eq!(compute_storage_snapshot_byte_size(usize::MAX, 1, 0), None);
    assert_eq!(
        compute_storage_snapshot_byte_size(0, 8_000_000, 0), // 288 MB > 256 MiB
        None
    );
    assert_eq!(
        compute_storage_snapshot_byte_size(0, 0, (K_STORAGE_SNAPSHOT_MAX_BYTES as usize) / 2),
        None
    );

    let mut name_pool = Vec::new();
    let mut append_name = |s: &str| -> (u32, u16) {
        let off = name_pool.len() as u32;
        let units = u16s(s);
        let len = units.len() as u16;
        name_pool.extend_from_slice(&units);
        (off, len)
    };
    let (root_off, root_len) = append_name("Work");
    let (sub_off, sub_len) = append_name("Sub");
    let (file_off, file_len) = append_name("movie.mkv");

    let src = StorageSnapshotPayload {
        root_path: u16s(r"C:\Work"),
        is_partial: true,
        nodes: vec![
            StorageSnapshotNodeWire {
                parent_idx: u32::MAX,
                name_offset: root_off,
                name_len: root_len,
                flags: StorageSnapshotNodeFlags::DIR.bits(),
                reserved: 0,
                logical_bytes: 0,
                allocated_bytes: 0,
                modified_time: 1000,
            },
            StorageSnapshotNodeWire {
                parent_idx: 0,
                name_offset: sub_off,
                name_len: sub_len,
                flags: StorageSnapshotNodeFlags::DIR.bits(),
                reserved: 0,
                logical_bytes: 0,
                allocated_bytes: 0,
                modified_time: 2000,
            },
            StorageSnapshotNodeWire {
                parent_idx: 1,
                name_offset: file_off,
                name_len: file_len,
                flags: (StorageSnapshotNodeFlags::ALLOCATED_KNOWN
                    | StorageSnapshotNodeFlags::SPARSE_OR_COMPRESSED)
                    .bits(),
                reserved: 0,
                logical_bytes: 500_000,
                allocated_bytes: 131_072,
                modified_time: 3000,
            },
        ],
        name_pool,
    };

    let total_bytes = compute_storage_snapshot_byte_size(
        src.root_path.len(),
        src.nodes.len(),
        src.name_pool.len(),
    )
    .expect("valid byte size") as usize;
    let mut buf = vec![0u8; total_bytes];
    assert!(!serialize_storage_snapshot_into(
        &src,
        &mut buf[..total_bytes - 1]
    ));
    assert!(serialize_storage_snapshot_into(&src, &mut buf));

    let parsed = parse_storage_snapshot(&buf).expect("valid storage snapshot");
    assert_eq!(parsed, src);

    // 1) Truncated
    assert_eq!(parse_storage_snapshot(&[]), None);
    assert_eq!(
        parse_storage_snapshot(&buf[..StorageSnapshotHeader::WIRE_SIZE - 1]),
        None
    );
    assert_eq!(parse_storage_snapshot(&buf[..buf.len() - 1]), None);

    // 2) Bad magic
    let mut bad_magic = buf.clone();
    bad_magic[0] ^= 0x01;
    assert_eq!(parse_storage_snapshot(&bad_magic), None);

    // 3) Bad version
    let mut bad_ver = buf.clone();
    bad_ver[4..8].copy_from_slice(&(K_STORAGE_SNAPSHOT_VERSION + 1).to_le_bytes());
    assert_eq!(parse_storage_snapshot(&bad_ver), None);

    // 3b) Exceeding K_STORAGE_SNAPSHOT_MAX_NODES rejected
    let mut bad_nodes = buf.clone();
    bad_nodes[8..12].copy_from_slice(&(K_STORAGE_SNAPSHOT_MAX_NODES + 1).to_le_bytes());
    assert_eq!(parse_storage_snapshot(&bad_nodes), None);

    // 4) payload_bytes mismatch
    let mut bad_len = buf.clone();
    bad_len[24..32].copy_from_slice(&((total_bytes as u64) + 1).to_le_bytes());
    assert_eq!(parse_storage_snapshot(&bad_len), None);
    bad_len[24..32].copy_from_slice(&((total_bytes as u64) - 1).to_le_bytes());
    assert_eq!(parse_storage_snapshot(&bad_len), None);

    let nodes_base = StorageSnapshotHeader::WIRE_SIZE + src.root_path.len() * 2;

    // 5) Out-of-range parent_idx
    let mut bad_parent = buf.clone();
    let mut bad_node = src.nodes[1];
    bad_node.parent_idx = src.nodes.len() as u32;
    bad_parent[nodes_base + StorageSnapshotNodeWire::WIRE_SIZE
        ..nodes_base + 2 * StorageSnapshotNodeWire::WIRE_SIZE]
        .copy_from_slice(&bad_node.to_le_bytes());
    assert_eq!(parse_storage_snapshot(&bad_parent), None);

    // 6) Out-of-range name_offset + name_len (past pool & u32::MAX wrap)
    let mut bad_slice = buf.clone();
    let mut bad_name = src.nodes[2];
    bad_name.name_offset = (src.name_pool.len() as u32) - 1;
    bad_name.name_len = 2;
    bad_slice[nodes_base + 2 * StorageSnapshotNodeWire::WIRE_SIZE
        ..nodes_base + 3 * StorageSnapshotNodeWire::WIRE_SIZE]
        .copy_from_slice(&bad_name.to_le_bytes());
    assert_eq!(parse_storage_snapshot(&bad_slice), None);

    bad_name.name_offset = u32::MAX;
    bad_name.name_len = 4;
    bad_slice[nodes_base + 2 * StorageSnapshotNodeWire::WIRE_SIZE
        ..nodes_base + 3 * StorageSnapshotNodeWire::WIRE_SIZE]
        .copy_from_slice(&bad_name.to_le_bytes());
    assert_eq!(parse_storage_snapshot(&bad_slice), None);
}

#[test]
fn snapshot_format_v3_owning_and_pooled_byte_identical_and_rejections() {
    assert_eq!(SnapshotSharedHeader::WIRE_SIZE, 24);
    assert_eq!(SnapshotSharedHeader::GENERATION_OFFSET, 8);
    assert!(is_snapshot_format_compatible(K_SNAPSHOT_FORMAT_VERSION));
    assert!(!is_snapshot_format_compatible(2));

    let hdr = SnapshotSharedHeader {
        format_version: K_SNAPSHOT_FORMAT_VERSION,
        reserved: 0,
        generation: 42,
        payload_size_bytes: 1234,
    };
    let hdr_bytes = hdr.to_le_bytes();
    assert_eq!(
        u64::from_le_bytes(hdr_bytes[8..16].try_into().expect("8 bytes")),
        42
    );
    assert_eq!(SnapshotSharedHeader::from_le_bytes(hdr_bytes), hdr);

    let proj_path = u16s(r"C:\Proj");
    let e1 = SnapshotDirectoryEntry {
        name: u16s("readme.md"),
        is_directory: false,
        size_bytes: 1024,
        allocated_size_bytes: 4096,
        allocated_size_known: true,
        attributes: 0x20,
        creation_time: 10,
        last_modified_time: 20,
        volume_row_id: 3,
        file_id_low: 501,
        file_id_high: 0,
        parent_id_low: 500,
        parent_id_high: 0,
    };
    let e2 = SnapshotDirectoryEntry {
        name: u16s("sub"),
        is_directory: true,
        allocated_size_known: false,
        volume_row_id: 3,
        file_id_low: 502,
        parent_id_low: 500,
        ..Default::default()
    };

    let mut owning = BTreeMap::new();
    owning.insert(
        proj_path.clone(),
        SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries: vec![e1.clone(), e2.clone()],
            volume_row_id: 3,
            directory_id_low: 500,
            ..Default::default()
        },
    );

    let mut builder = PooledSnapshotDirectoryBuilder::new();
    builder.set_status(DirectoryEnumerationStatus::Success);
    builder.set_identity(3, 500, 0, 0, 0);
    assert!(builder.add_entry(
        &e1.name,
        e1.is_directory,
        e1.size_bytes,
        e1.allocated_size_bytes,
        e1.allocated_size_known,
        e1.attributes,
        e1.creation_time,
        e1.last_modified_time,
        e1.volume_row_id,
        e1.file_id_low,
        e1.file_id_high,
        e1.parent_id_low,
        e1.parent_id_high,
    ));
    assert!(builder.add_entry(
        &e2.name,
        e2.is_directory,
        e2.size_bytes,
        e2.allocated_size_bytes,
        e2.allocated_size_known,
        e2.attributes,
        e2.creation_time,
        e2.last_modified_time,
        e2.volume_row_id,
        e2.file_id_low,
        e2.file_id_high,
        e2.parent_id_low,
        e2.parent_id_high,
    ));
    let mut built = builder.build();
    let cloned = built.clone();
    built.name_chars.fill(u16::from(b'X'));
    drop(built);

    let mut pooled = BTreeMap::new();
    pooled.insert(proj_path.clone(), cloned);

    let owning_bytes = serialize_snapshot(&owning).expect("serialize owning");
    let pooled_bytes = serialize_pooled_snapshot(&pooled).expect("serialize pooled");
    assert_eq!(owning_bytes, pooled_bytes);

    let exact_size = serialized_pooled_snapshot_size(&pooled);
    assert_eq!(exact_size, pooled_bytes.len());
    let mut dest = vec![0u8; exact_size];
    assert!(!serialize_pooled_snapshot_to(
        &pooled,
        &mut dest[..exact_size - 1]
    ));
    assert!(serialize_pooled_snapshot_to(&pooled, &mut dest));
    assert_eq!(dest, owning_bytes);

    let parsed = parse_snapshot(&dest).expect("parse snapshot");
    assert_eq!(parsed.len(), 1);
    let parsed_dir = &parsed[&proj_path];
    assert_eq!(parsed_dir.entries.len(), 2);
    assert_eq!(parsed_dir.entries[0].name, u16s("readme.md"));
    assert!(parsed_dir.entries[0].allocated_size_known);
    assert_eq!(parsed_dir.entries[0].allocated_size_bytes, 4096);
    assert_eq!(parsed_dir.entries[1].name, u16s("sub"));
    assert!(!parsed_dir.entries[1].allocated_size_known);

    // Truncated and trailing rejected
    assert_eq!(parse_snapshot(&dest[..dest.len() - 1]), None);
    let mut with_garbage = dest;
    with_garbage.push(0xFF);
    assert_eq!(parse_snapshot(&with_garbage), None);
    assert_eq!(parse_snapshot(&[]), None);

    // Empty snapshot is 4 bytes
    let empty: BTreeMap<Vec<u16>, SnapshotDirectory> = BTreeMap::new();
    assert_eq!(serialized_snapshot_size(&empty), 4);
    let empty_bytes = serialize_snapshot(&empty).expect("serialize empty");
    assert!(
        parse_snapshot(&empty_bytes)
            .expect("parse empty")
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// WindowsPath normalization, prefix matching, IndexHealth
// ---------------------------------------------------------------------------

#[test]
fn windows_path_ordinal_comparison_and_unc_normalization() {
    assert_eq!(
        normalize_windows_path_for_prefix_match(r"\\?\C:\Users//Alice\"),
        r"C:\Users\Alice"
    );
    assert_eq!(
        normalize_windows_path_for_prefix_match(r"\\?\UNC\Srv\Share\Sub\"),
        r"\\Srv\Share\Sub"
    );
    assert_eq!(
        normalize_windows_path_for_prefix_match(r"\\?\unc\Srv\Share\"),
        r"\\Srv\Share"
    );
    assert_eq!(normalize_windows_path_for_prefix_match(r"C:\"), r"C:\");
    assert_eq!(normalize_windows_path_for_prefix_match(r"\\"), r"\\");
    assert_eq!(normalize_windows_path_for_prefix_match(""), "");

    assert!(is_same_or_descendant_windows_path(
        r"c:\work\sub\file.txt",
        r"C:\Work"
    ));
    assert!(is_same_or_descendant_windows_path(
        r"\\?\C:\Work\",
        "c:/work"
    ));
    assert!(is_same_or_descendant_windows_path(
        r"\\?\UNC\Srv\Share\Dir\a.txt",
        r"\\srv\share"
    ));
    // Component boundary: C:\Work2 is NOT a descendant of C:\Work.
    assert!(!is_same_or_descendant_windows_path(
        r"C:\Work2\file.txt",
        r"C:\Work"
    ));
    assert!(!is_same_or_descendant_windows_path("", r"C:\Work"));

    assert!(windows_path_equal(
        r"C:\Alpha\File.TXT",
        r"c:\alpha\file.txt"
    ));
    assert!(case_insensitive_path_less(r"C:\a", r"C:\B"));
    assert_eq!(
        compare_windows_path(r"C:\a", r"C:\A"),
        std::cmp::Ordering::Equal
    );
}

#[test]
fn settings_longest_prefix_wins_include_exclude_rules() {
    let mut vol = VolumeSetting {
        key: r"C:\".to_owned(),
        enabled: true,
        rules: vec![
            DirectoryRule {
                path: r"C:\Build".to_owned(),
                include: false,
            },
            DirectoryRule {
                path: r"C:\Build\Keep\".to_owned(),
                include: true,
            },
            DirectoryRule {
                path: r"C:\Build\Keep\Tmp".to_owned(),
                include: false,
            },
        ],
    };
    assert!(is_path_included(&vol, r"C:\Docs\a.txt"));
    assert!(!is_path_included(&vol, r"C:\Build\obj.o"));
    assert!(is_path_included(&vol, r"C:\Build\Keep\artifact.exe"));
    assert!(!is_path_included(&vol, r"C:\Build\Keep\Tmp\junk.bin"));
    assert!(is_path_included(&vol, r"C:\Builder\tool.exe"));

    vol.enabled = false;
    assert!(!is_path_included(&vol, r"C:\Build\Keep\artifact.exe"));
}

#[test]
fn index_health_precedence_and_detail_condition_preservation() {
    let all_healthy = VolumeIndexConditions {
        privileged_connection_active: true,
        reachable: true,
        ..Default::default()
    };
    assert_eq!(derive_index_health(&all_healthy), IndexHealth::FullyIndexed);
    assert_eq!(
        index_health_name(IndexHealth::FullyIndexed),
        "Fully Indexed"
    );
    assert_eq!(
        applicable_index_conditions(&all_healthy),
        vec![IndexCondition::FullyIndexed]
    );

    let disconnected_mid_scan = VolumeIndexConditions {
        privileged_connection_active: false,
        reachable: true,
        scanning: true,
        needs_reconciliation: true,
        partially_indexed: true,
    };
    assert_eq!(
        derive_index_health(&disconnected_mid_scan),
        IndexHealth::Unavailable
    );
    let conds = applicable_index_conditions(&disconnected_mid_scan);
    assert_eq!(
        conds,
        vec![
            IndexCondition::Unavailable,
            IndexCondition::CurrentlyIndexing,
            IndexCondition::NeedsReconciliation,
            IndexCondition::PartiallyIndexed,
        ]
    );
    assert_eq!(index_condition_name(conds[0]), "Unavailable");

    assert_eq!(
        derive_index_health(&VolumeIndexConditions {
            privileged_connection_active: true,
            reachable: true,
            scanning: true,
            needs_reconciliation: true,
            partially_indexed: true,
        }),
        IndexHealth::CurrentlyIndexing
    );
    assert_eq!(
        derive_index_health(&VolumeIndexConditions {
            privileged_connection_active: true,
            reachable: true,
            scanning: false,
            needs_reconciliation: true,
            partially_indexed: true,
        }),
        IndexHealth::NeedsReconciliation
    );
    assert_eq!(
        derive_index_health(&VolumeIndexConditions {
            privileged_connection_active: true,
            reachable: true,
            scanning: false,
            needs_reconciliation: false,
            partially_indexed: true,
        }),
        IndexHealth::PartiallyIndexed
    );
}

// ---------------------------------------------------------------------------
// Strict Settings JSON parser & atomic .bak preservation
// ---------------------------------------------------------------------------

#[test]
fn strict_settings_parser_rejects_duplicates_unicode_aliases_depth_65_and_oversized() {
    // Duplicate literal key
    let (_, valid, _) = parse_settings_bytes(
        br#"{"schemaVersion":1,"schemaVersion":2}"#,
        Settings::default(),
    );
    assert!(!valid);

    // Duplicate key via \uXXXX alias
    let (_, valid, _) = parse_settings_bytes(
        br#"{"schemaVersion":1,"\u0073chemaVersion":2}"#,
        Settings::default(),
    );
    assert!(!valid);

    // Duplicate surrogate-pair key
    let (_, valid, _) = parse_settings_bytes(
        "{\"\\uD83D\\uDE00\":1,\"\u{1F600}\":2}".as_bytes(),
        Settings::default(),
    );
    assert!(!valid);

    // Non-object root
    let (_, valid, _) = parse_settings_bytes(b"[1, 2, 3]", Settings::default());
    assert!(!valid);

    // Invalid UTF-8
    let (_, valid, _) = parse_settings_bytes(b"{\"a\":\"\xFF\"}", Settings::default());
    assert!(!valid);

    // > 1 MiB
    let huge = vec![b' '; K_MAX_SETTINGS_BYTES + 1];
    let (_, valid, _) = parse_settings_bytes(&huge, Settings::default());
    assert!(!valid);

    // Depth 64 allowed, depth 65 rejected
    assert_eq!(K_MAX_JSON_DEPTH, 64);
    let mut depth64 = String::new();
    for _ in 0..64 {
        depth64.push_str("{\"a\":");
    }
    depth64.push('1');
    for _ in 0..64 {
        depth64.push('}');
    }
    let (_, valid64, _) = parse_settings_bytes(depth64.as_bytes(), Settings::default());
    assert!(valid64);

    let mut depth65 = String::new();
    for _ in 0..65 {
        depth65.push_str("{\"a\":");
    }
    depth65.push('1');
    for _ in 0..65 {
        depth65.push('}');
    }
    let (_, valid65, _) = parse_settings_bytes(depth65.as_bytes(), Settings::default());
    assert!(!valid65);
}

#[test]
fn settings_independent_section_fallback_and_atomic_bak_preservation() {
    let dir = TempDir::new().expect("tempdir");
    let settings_file = dir.path().join("settings.json");
    let log_file = dir.path().join("settings.log");
    let settings_str = settings_file.to_string_lossy().into_owned();
    let log_str = log_file.to_string_lossy().into_owned();

    // Valid appearance + invalid search section
    let partial_bad = br#"{
  "schemaVersion": 1,
  "appearance": {"theme": "Dark", "density": "Comfortable", "viewMode": "Grid"},
  "search": {"retainSearchHistory": "bad-bool"}
}"#;
    std::fs::write(&settings_file, partial_bad).expect("write settings");

    let loaded = load_settings_from_path(&settings_str, true, Some(&log_str));
    assert_eq!(loaded.theme, ThemePreference::Dark);
    assert_eq!(loaded.density, DensityPreference::Comfortable);
    assert_eq!(loaded.default_view_mode, BrowseViewMode::Grid);
    assert!(loaded.retain_search_history);
    // Original left untouched; .bak preserved atomically
    assert_eq!(
        std::fs::read(&settings_file).expect("read original"),
        partial_bad
    );
    assert_eq!(
        std::fs::read(dir.path().join("settings.json.bak")).expect("read bak"),
        partial_bad
    );

    // Save & reload round-trip
    assert!(save_settings_to_path(&loaded, &settings_str));
    let reloaded = load_settings_from_path(&settings_str, false, Some(&log_str));
    assert_eq!(reloaded.theme, ThemePreference::Dark);
    assert_eq!(reloaded.density, DensityPreference::Comfortable);
    assert_eq!(reloaded.default_view_mode, BrowseViewMode::Grid);

    // Oversized corrupt file (> 1 MiB) must NOT overwrite .bak
    let bak_before = std::fs::read(dir.path().join("settings.json.bak")).expect("read bak");
    let oversized = vec![b'x'; K_MAX_SETTINGS_BYTES + 128];
    std::fs::write(&settings_file, &oversized).expect("write oversized");
    let fallback = load_settings_from_path(&settings_str, true, Some(&log_str));
    assert_eq!(fallback.theme, ThemePreference::FollowSystem);
    assert_eq!(
        std::fs::read(dir.path().join("settings.json.bak")).expect("read bak after oversized"),
        bak_before
    );
}

// ---------------------------------------------------------------------------
// Diagnostics atomic log append + redaction
// ---------------------------------------------------------------------------

#[test]
fn diagnostics_codes_atomic_append_and_bundle_redaction() {
    assert_eq!(
        diagnostic_code_name(DiagnosticCode::Unknown),
        "FFDIAG_UNKNOWN"
    );
    assert_eq!(
        diagnostic_code_name(DiagnosticCode::AuthenticodePinsUnconfigured),
        "FFDIAG_AUTHENTICODE_PINS_UNCONFIGURED"
    );
    assert_eq!(
        diagnostic_code_name(DiagnosticCode::UiShutdownPhase),
        "FFDIAG_UI_SHUTDOWN_PHASE"
    );

    let hashed = redact_path(r"C:\Users\Alice\SecretProject", false);
    assert!(!hashed.contains("Alice"));
    assert!(!hashed.contains("SecretProject"));
    assert_eq!(hashed.split('\\').count(), 4);
    assert_eq!(hash_path_component("Alice").len(), 8);

    let dir = TempDir::new().expect("tempdir");
    let log_path = dir.path().join("diagnostics.log");
    let bundle_redacted = dir.path().join("bundle_redacted.txt");
    let bundle_literal = dir.path().join("bundle_literal.txt");

    let ev1 = DiagnosticEvent::new(
        DiagnosticCategory::InaccessibleDirectory,
        DiagnosticCode::DirectoryAccessDenied,
        r"C:\Users\Alice\Private Folder\file.txt",
        "C:",
        "access-denied",
        5,
        0,
    );
    let ev2 = DiagnosticEvent::new(
        DiagnosticCategory::DatabaseError,
        DiagnosticCode::AuthenticodePinsUnconfigured,
        r"D:\Secret\db.sqlite",
        "D:",
        "pins-unconfigured",
        0x8007_0005,
        1,
    );

    let log_str = log_path.to_string_lossy().into_owned();
    assert!(append_diagnostic_to_path(
        &log_str,
        &ev1,
        DiagnosticFormat::Text
    ));
    assert!(append_diagnostic_to_path(
        &log_str,
        &ev2,
        DiagnosticFormat::Json
    ));

    assert!(export_diagnostic_bundle_from_log(
        &log_str,
        &bundle_redacted.to_string_lossy(),
        false
    ));
    let redacted_text = std::fs::read_to_string(&bundle_redacted).expect("read redacted bundle");
    assert!(!redacted_text.contains("Alice"));
    assert!(!redacted_text.contains("Private Folder"));
    assert!(!redacted_text.contains("Secret"));
    assert!(redacted_text.contains("inaccessible-directory: 1"));
    assert!(redacted_text.contains("database-error: 1"));
    assert!(redacted_text.contains("0x00000005: 1"));
    assert!(redacted_text.contains("0x80070005: 1"));

    assert!(export_diagnostic_bundle_from_log(
        &log_str,
        &bundle_literal.to_string_lossy(),
        true
    ));
    let literal_text = std::fs::read_to_string(&bundle_literal).expect("read literal bundle");
    assert!(literal_text.contains(r"C:\Users\Alice\Private Folder\file.txt"));
    assert!(literal_text.contains(r"D:\\Secret\\db.sqlite"));
}
