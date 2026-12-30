//! Targeted regression tests for R5 fixes in `ff-engine`:
//! - `VolumeSessionManager` `{2,2}` peer compatibility (`!supports_scan_attempt_started`),
//!   `JournalId` mismatch reconciliation, and `scan_batch_failed` / `ScanFailed`
//!   aborting reconciliation without pruning live entries.
//! - `UiServer` `AccessDenied` / `NotFound` directory request clearing stale
//!   `Success` snapshot entries via `publish_snapshot()`.

use std::collections::BTreeMap;
use std::fs;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::thread;
use std::time::{Duration, Instant};

use ff_engine::background_crawler::BackgroundVolumeCrawler;
use ff_engine::directory_watcher::DirectoryWatcher;
use ff_engine::index_pipeline::{
    IndexPipeline, ReconciliationPassOutcome, SecondaryPruningBoundary, VolumeWriteFaultBoundary,
};
use ff_engine::privileged_connection::PrivilegedConnection;
use ff_engine::snapshot_publisher::SnapshotPublisher;
use ff_engine::ui_server::UiServer;
use ff_engine::volume_identity::resolve_volume_key_for_drive_letter;
use ff_engine::volume_session_manager::VolumeSessionManager;
use ff_indexstore::identity::VolumeKey;
use ff_ipc::handle::OwnedHandle;
use ff_ipc::pipe_framing::{FrameReadStatus, PipeFraming, ReceivedFrame};
use ff_ipc::pipe_listener::PipeListener;
use ff_protocol::commands::{
    CloseUsnJournalRequest, HandshakeAckPayload, HandshakeRequest, JournalId,
    JournalRecordBatchV2Header, JournalRecordBatchV3Header, JournalResumeInvalidPayload,
    MessageType, OpenUsnJournalRequest, ScanAttemptStartedPayload, ScanCompletePayload,
    ScanFailedPayload, ScanRecordBatchHeader, ScanRecordBatchV2Header, StartVolumeScanRequest,
    UsnJournalOpenedPayload, VolumeId, VolumeInfo, VolumeList,
};
use ff_protocol::frame::validate_frame;
use ff_protocol::records::{
    K_USN_FIELD_MASK_ALL, K_USN_FIELD_MASK_V2, MftRecordFixedV1, MftRecordFixedV2, MftRecordV1,
    MftRecordV2, UsnDeltaFixedV2, UsnDeltaFixedV3, UsnDeltaV2, UsnDeltaV3,
    serialize_usn_delta_v2_batch, serialize_usn_delta_v3_batch,
};
use ff_protocol::settings::{DirectoryRule, VolumeSetting};
use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, SnapshotDirectory, SnapshotSharedHeader,
    is_snapshot_format_compatible, parse_snapshot,
};
use ff_protocol::ui_protocol::{
    DirectoryErrorPayload, DirectoryErrorReason, IndexedSearchRequest, IndexedSearchStatus,
    NewGenerationPayload, RequestDirectoryPayload, SubscribeAckPayload, UiMessageType,
};
use ff_protocol::version::ProtocolVersion;
use ff_protocol::windows_path::windows_path_equal_u16;
use ff_setup::security_descriptors::build_current_user_pipe_security_descriptor;
use tempfile::TempDir;
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FlushFileBuffers, OPEN_EXISTING,
};
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
    VirtualQuery,
};
use windows_sys::Win32::System::Pipes::DisconnectNamedPipe;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
}

const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;

static R5_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_token(tag: &str) -> String {
    format!(
        "{tag}_{}_{}",
        std::process::id(),
        R5_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn current_session_id() -> u32 {
    let mut sid = 0u32;
    // SAFETY: `GetCurrentProcessId` takes no parameters and `sid` is stack storage.
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) };
    assert_ne!(ok, 0);
    sid
}

fn to_u16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut v = to_u16(s);
    v.push(0);
    v
}

fn make_mft_v2(
    frn: u64,
    parent_frn: u64,
    name: &str,
    size_bytes: u64,
    alloc_bytes: u64,
    attrs: u32,
) -> MftRecordV2 {
    let u16_name = to_u16(name);
    MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: frn,
            parent_file_reference_number: parent_frn,
            creation_time: 100,
            last_modified_time: 200,
            last_access_time: 300,
            size_bytes,
            allocated_size_bytes: alloc_bytes,
            file_attributes: attrs,
            file_name_length_chars: u16_name.len() as u16,
        },
        file_name: u16_name,
    }
}

fn serialize_mft_batch_v2(records: &[MftRecordV2]) -> Vec<u8> {
    let mut out = Vec::new();
    for rec in records {
        out.extend_from_slice(&rec.fixed.to_le_bytes());
        for &unit in &rec.file_name {
            out.extend_from_slice(&unit.to_le_bytes());
        }
    }
    out
}

fn encode_scan_batch_v2(vol_id: VolumeId, records: &[MftRecordV2]) -> Vec<u8> {
    let hdr = ScanRecordBatchV2Header {
        volume_id: vol_id,
        record_count: records.len() as u32,
        resume_cursor_len: 0,
        record_format_version: 2,
    };
    let mut payload = hdr.to_le_bytes().to_vec();
    payload.extend_from_slice(&serialize_mft_batch_v2(records));
    payload
}

fn read_svc_frame(
    pipe: &OwnedHandle,
    shutdown: &ff_ipc::handle::EventGuard,
    deadline: Instant,
) -> ReceivedFrame {
    loop {
        let (status, frame) = PipeFraming::read_frame_overlapped_detailed_with_validator(
            pipe,
            Some(shutdown),
            Some(deadline),
            validate_frame,
        );
        assert_eq!(status, FrameReadStatus::Ok, "expected Ok service frame");
        let frame = frame.expect("frame present");
        if frame.header.message_type == MessageType::Heartbeat.to_u16() {
            assert!(PipeFraming::write_frame_overlapped_empty(
                pipe,
                MessageType::HeartbeatAck.to_u16(),
                Some(shutdown),
                Some(deadline),
            ));
            continue;
        }
        return frame;
    }
}

fn drain_service_pipe_until_close(pipe: &OwnedHandle, shutdown: &ff_ipc::handle::EventGuard) {
    loop {
        let deadline = Instant::now() + Duration::from_secs(2);
        let (status, frame) = PipeFraming::read_frame_overlapped_detailed_with_validator(
            pipe,
            Some(shutdown),
            Some(deadline),
            validate_frame,
        );
        match status {
            FrameReadStatus::Ok => {
                if let Some(f) = frame
                    && f.header.message_type == MessageType::Heartbeat.to_u16()
                {
                    let _ = PipeFraming::write_frame_overlapped_empty(
                        pipe,
                        MessageType::HeartbeatAck.to_u16(),
                        Some(shutdown),
                        Some(deadline),
                    );
                }
            }
            FrameReadStatus::Timeout => continue,
            _ => break,
        }
    }
}

fn connect_pipe_client(pipe_name: &str) -> OwnedHandle {
    let wide = to_wide_nul(pipe_name);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        // SAFETY: `CreateFileW` returns a newly opened handle or `INVALID_HANDLE_VALUE`.
        if let Some(h) = unsafe { OwnedHandle::from_raw(raw) } {
            return h;
        }
        assert!(
            Instant::now() < deadline,
            "timed out connecting to pipe {pipe_name}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn read_ui_frame_timeout(client: &OwnedHandle, timeout: Duration) -> Option<ReceivedFrame> {
    let deadline = Instant::now() + timeout;
    let (status, frame) = PipeFraming::read_frame_overlapped_detailed_with_validator(
        client,
        None,
        Some(deadline),
        ff_protocol::frame::validate_ui_frame,
    );
    match status {
        FrameReadStatus::Ok => frame,
        _ => None,
    }
}

fn read_mapped_snapshot_section(
    section_name: &str,
    expected_generation: u64,
) -> Option<BTreeMap<Vec<u16>, SnapshotDirectory>> {
    if expected_generation == 0 {
        return None;
    }
    let wide = to_wide_nul(section_name);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    if mapping.is_null() {
        return None;
    }
    // SAFETY: `mapping` is a valid file mapping handle.
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
    if view.Value.is_null() {
        // SAFETY: `mapping` is owned by this function.
        unsafe {
            let _ = CloseHandle(mapping);
        }
        return None;
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `view.Value` is valid and `mbi` is stack-allocated.
    let queried = unsafe {
        VirtualQuery(
            view.Value,
            &raw mut mbi,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    } == size_of::<MEMORY_BASIC_INFORMATION>();

    let mut parsed = None;
    if queried && mbi.RegionSize >= SnapshotSharedHeader::WIRE_SIZE {
        // SAFETY: `view.Value` is mapped read-only for `mbi.RegionSize` bytes.
        let base_slice =
            unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), mbi.RegionSize) };
        let header_arr: [u8; SnapshotSharedHeader::WIRE_SIZE] = base_slice
            [..SnapshotSharedHeader::WIRE_SIZE]
            .try_into()
            .ok()?;
        let header = SnapshotSharedHeader::from_le_bytes(header_arr);
        fence(Ordering::Acquire);
        if is_snapshot_format_compatible(header.format_version)
            && header.generation != 0
            && header.generation == expected_generation
            && header.payload_size_bytes <= u64::MAX - SnapshotSharedHeader::WIRE_SIZE as u64
        {
            let total = (SnapshotSharedHeader::WIRE_SIZE as u64) + header.payload_size_bytes;
            if total <= mbi.RegionSize as u64 {
                let end = usize::try_from(total).ok()?;
                parsed = parse_snapshot(&base_slice[SnapshotSharedHeader::WIRE_SIZE..end]);
            }
        }
    }

    // SAFETY: `view` and `mapping` are owned here.
    unsafe {
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(mapping);
    }
    parsed
}

// ---------------------------------------------------------------------------
// R5 Regression 1: VolumeSessionManager {2,2} peer compat (!ScanAttemptStarted)
// ---------------------------------------------------------------------------

#[test]
fn r5_volume_session_manager_v2_2_peer_compat_accepts_scan_without_attempt_started() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("vsm_v22.db").to_string_lossy().into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let c_key = resolve_volume_key_for_drive_letter(b'C' as u16)
        .unwrap_or_else(|| VolumeKey::new([0x33; 16], 0x1234_5678));
    let expected_row = pipeline.resolve_volume(&c_key);
    assert_ne!(expected_row.0, 0);

    let pipe_name = format!(r"\\.\pipe\FastFiles.R5.V22.{}", unique_token("v22"));
    let sd = build_current_user_pipe_security_descriptor().expect("pipe SD");
    let sa = sd.as_security_attributes();

    let journal_opened_done = Arc::new(AtomicBool::new(false));
    let j_done = Arc::clone(&journal_opened_done);

    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&pipe_name, Some(&sa), 4, move |server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let hs = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(hs.header.message_type, MessageType::Handshake.to_u16());
            let _ = HandshakeRequest::decode(&hs.payload).expect("decode Handshake");

            // Negotiate {2,2}: pre-ScanAttemptStarted peer.
            let ack = HandshakeAckPayload {
                negotiated_version: ProtocolVersion { major: 2, minor: 2 },
            };
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::HandshakeAck.to_u16(),
                &ack.to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            let ev = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                ev.header.message_type,
                MessageType::EnumerateVolumes.to_u16()
            );
            let vlist = VolumeList {
                volumes: vec![VolumeInfo {
                    id: VolumeId(1),
                    drive_letter: b'C' as u16,
                }],
            };
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::VolumeList.to_u16(),
                &vlist.encode().expect("encode VolumeList"),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            let start_scan = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                start_scan.header.message_type,
                MessageType::StartVolumeScan.to_u16()
            );
            let parsed_start = StartVolumeScanRequest::decode(&start_scan.payload).unwrap();
            assert_eq!(parsed_start.volume_id, VolumeId(1));

            // Intentionally DO NOT send ScanAttemptStarted (since peer is {2,2}).
            let batch = encode_scan_batch_v2(
                VolumeId(1),
                &[
                    make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                    make_mft_v2(10, 5, "R5V22Dir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                    make_mft_v2(
                        11,
                        10,
                        "v2_2_compat_file.txt",
                        512,
                        4096,
                        K_FILE_ATTRIBUTE_ARCHIVE,
                    ),
                ],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanRecordBatchV2.to_u16(),
                &batch,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanComplete.to_u16(),
                &ScanCompletePayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            let open_usn = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                open_usn.header.message_type,
                MessageType::OpenUsnJournal.to_u16()
            );
            let opened = UsnJournalOpenedPayload {
                volume_id: VolumeId(1),
                journal_id: JournalId(1001),
                current_usn: 5000,
            };
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &opened.to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            j_done.store(true, Ordering::Release);

            // Keep pipe alive until shutdown.
            drain_service_pipe_until_close(&server_pipe, &shutdown);
            // SAFETY: `server_pipe` is an open server pipe handle owned by this worker.
            unsafe {
                let _ = FlushFileBuffers(server_pipe.as_raw());
                let _ = DisconnectNamedPipe(server_pipe.as_raw());
            }
        })
        .expect("start mock service pipe");

    let conn = Arc::new(PrivilegedConnection::new());
    conn.set_control_pipe_name_for_testing(pipe_name);
    conn.set_service_identity_verifier_for_testing(Arc::new(|_| true));
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    vm.start(tmp.path().to_path_buf());

    let wait_until = Instant::now() + Duration::from_secs(5);
    while (!journal_opened_done.load(Ordering::Acquire) || !pipeline.has_indexed_entries())
        && Instant::now() < wait_until
    {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(journal_opened_done.load(Ordering::Acquire));

    // Give VSM a moment to persist UsnJournalOpened metadata.
    let meta_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < meta_deadline {
        if let Some(m) = pipeline.get_volume_metadata(expected_row)
            && m.scan_complete
            && m.journal_id == Some(1001)
        {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    let meta = pipeline
        .get_volume_metadata(expected_row)
        .expect("volume metadata");
    assert!(meta.scan_complete);
    assert_eq!(meta.journal_id, Some(1001));
    // J2: first open must NOT advance durable resume_usn to the advertised tail (5000) before
    // backlog batches or an empty catch-up checkpoint are delivered.
    assert_eq!(meta.resume_usn, 0);

    let resp = pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 16,
            query: to_u16("v2_2_compat_file.txt"),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp.status, IndexedSearchStatus::Completed);
    assert_eq!(resp.candidates.len(), 1);

    vm.stop();
    listener.stop();
    pipeline.close();
}

// ---------------------------------------------------------------------------
// R5 Regression 2: JournalId mismatch triggers reconciliation +
// scan_batch_failed & ScanFailed abort reconciliation without pruning live entries
// ---------------------------------------------------------------------------

#[test]
fn r5_volume_session_manager_journal_mismatch_and_scan_batch_failed_preserve_live_entries() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp
        .path()
        .join("vsm_reconcile.db")
        .to_string_lossy()
        .into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let c_key = resolve_volume_key_for_drive_letter(b'C' as u16)
        .unwrap_or_else(|| VolumeKey::new([0x44; 16], 0xAABB_CCDD));
    let vol_id = pipeline.resolve_volume(&c_key);
    assert_ne!(vol_id.0, 0);
    assert!(pipeline.set_volume_available(vol_id, true, 1));
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(pipeline.apply_mft_batch_v2(
        vol_id,
        &[
            make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "R5LiveDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                11,
                10,
                "live_entry_must_survive.txt",
                2048,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_id));
    assert!(pipeline.set_journal_position(vol_id, 1001, 5000));

    let pipe_name = format!(r"\\.\pipe\FastFiles.R5.Recon.{}", unique_token("recon"));
    let sd = build_current_user_pipe_security_descriptor().expect("pipe SD");
    let sa = sd.as_security_attributes();

    let open_usn_received = Arc::new(AtomicBool::new(false));
    let rules_armed = Arc::new(AtomicBool::new(false));
    let recon_scan_done = Arc::new(AtomicBool::new(false));
    let scan_failed_done = Arc::new(AtomicBool::new(false));

    let open_usn_srv = Arc::clone(&open_usn_received);
    let rules_armed_srv = Arc::clone(&rules_armed);
    let recon_done_srv = Arc::clone(&recon_scan_done);
    let scan_failed_srv = Arc::clone(&scan_failed_done);

    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&pipe_name, Some(&sa), 4, move |server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(6);
            let hs = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(hs.header.message_type, MessageType::Handshake.to_u16());
            let ack = HandshakeAckPayload {
                negotiated_version: ProtocolVersion { major: 2, minor: 3 },
            };
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::HandshakeAck.to_u16(),
                &ack.to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            let ev = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                ev.header.message_type,
                MessageType::EnumerateVolumes.to_u16()
            );
            let vlist = VolumeList {
                volumes: vec![VolumeInfo {
                    id: VolumeId(1),
                    drive_letter: b'C' as u16,
                }],
            };
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::VolumeList.to_u16(),
                &vlist.encode().expect("encode VolumeList"),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            // Expect OpenUsnJournal(resume_usn = 5000).
            let open_usn = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                open_usn.header.message_type,
                MessageType::OpenUsnJournal.to_u16()
            );
            let open_req = OpenUsnJournalRequest::decode(&open_usn.payload).unwrap();
            assert_eq!(open_req.resume_usn, 5000);
            open_usn_srv.store(true, Ordering::Release);

            // Wait for test thread to arm the exclusion rule + pruning fault injector
            // after on_volume_list finished overwriting rules.
            let arm_wait = Instant::now() + Duration::from_secs(3);
            while !rules_armed_srv.load(Ordering::Acquire) && Instant::now() < arm_wait {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(rules_armed_srv.load(Ordering::Acquire));

            // Reply with mismatched JournalId (2002 != 1001) -> triggers reconciliation.
            let opened = UsnJournalOpenedPayload {
                volume_id: VolumeId(1),
                journal_id: JournalId(2002),
                current_usn: 42,
            };
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &opened.to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            // Expect CloseUsnJournal + StartVolumeScan.
            let close_usn = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                close_usn.header.message_type,
                MessageType::CloseUsnJournal.to_u16()
            );
            let close_req = CloseUsnJournalRequest::decode(&close_usn.payload).unwrap();
            assert_eq!(close_req.volume_id, VolumeId(1));

            let start_recon = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                start_recon.header.message_type,
                MessageType::StartVolumeScan.to_u16()
            );

            // Send ScanAttemptStarted, then a batch that hits rule-pruning fault
            // (omitting live_entry_must_survive.txt), followed by ScanComplete.
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanAttemptStarted.to_u16(),
                &ScanAttemptStartedPayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let failing_batch = encode_scan_batch_v2(
                VolumeId(1),
                &[
                    make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                    make_mft_v2(99, 5, "R5Excluded", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                ],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanRecordBatchV2.to_u16(),
                &failing_batch,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanComplete.to_u16(),
                &ScanCompletePayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            recon_done_srv.store(true, Ordering::Release);

            // Wait for second reconciliation triggered by request_reconciliation, then send ScanFailed.
            let second_recon = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                second_recon.header.message_type,
                MessageType::StartVolumeScan.to_u16()
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanAttemptStarted.to_u16(),
                &ScanAttemptStartedPayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanFailed.to_u16(),
                &ScanFailedPayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            scan_failed_srv.store(true, Ordering::Release);

            drain_service_pipe_until_close(&server_pipe, &shutdown);
            // SAFETY: `server_pipe` is an open server pipe handle owned by this worker.
            unsafe {
                let _ = FlushFileBuffers(server_pipe.as_raw());
                let _ = DisconnectNamedPipe(server_pipe.as_raw());
            }
        })
        .expect("start mock service pipe");

    let conn = Arc::new(PrivilegedConnection::new());
    conn.set_control_pipe_name_for_testing(pipe_name);
    conn.set_service_identity_verifier_for_testing(Arc::new(|_| true));
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    vm.start(tmp.path().to_path_buf());

    let wait_open = Instant::now() + Duration::from_secs(5);
    while !open_usn_received.load(Ordering::Acquire) && Instant::now() < wait_open {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(open_usn_received.load(Ordering::Acquire));

    // Arm exclusion rule + secondary pruning fault injector so the reconciliation batch fails.
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: vec![
                DirectoryRule {
                    path: r"C:\R5Excluded".to_owned(),
                    include: false,
                },
                // `is_entry_included_with` currently prefixes `setting.key` onto
                // `Projection::reconstruct_path` (which already includes the root segment `C:`).
                DirectoryRule {
                    path: r"C:\C:\R5Excluded".to_owned(),
                    include: false,
                },
            ],
        },
    );
    pipeline.set_secondary_pruning_fault_injector(Some(Arc::new(|boundary, _, _| {
        boundary == SecondaryPruningBoundary::MftRulePrune
    })));
    rules_armed.store(true, Ordering::Release);

    let wait_recon = Instant::now() + Duration::from_secs(5);
    while !recon_scan_done.load(Ordering::Acquire) && Instant::now() < wait_recon {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(recon_scan_done.load(Ordering::Acquire));

    // Give VSM a moment to finish handling ScanComplete with scan_batch_failed=true.
    let wait_abort = Instant::now() + Duration::from_secs(2);
    while pipeline.is_reconciliation_pass_active(vol_id) && Instant::now() < wait_abort {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !pipeline.is_reconciliation_pass_active(vol_id),
        "failed scan batch must abort reconciliation pass"
    );

    // Live entry MUST NOT have been pruned by the failed reconciliation pass!
    let live_resp = pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 16,
            query: to_u16("live_entry_must_survive.txt"),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(live_resp.status, IndexedSearchStatus::Completed);
    assert_eq!(live_resp.candidates.len(), 1);

    // Now also verify ScanFailed aborts a fresh reconciliation without pruning.
    assert!(vm.request_reconciliation(b'C' as u16));
    let wait_fail = Instant::now() + Duration::from_secs(5);
    while !scan_failed_done.load(Ordering::Acquire) && Instant::now() < wait_fail {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(scan_failed_done.load(Ordering::Acquire));
    let wait_abort2 = Instant::now() + Duration::from_secs(2);
    while pipeline.is_reconciliation_pass_active(vol_id) && Instant::now() < wait_abort2 {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!pipeline.is_reconciliation_pass_active(vol_id));

    let live_resp2 = pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 2,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 16,
            query: to_u16("live_entry_must_survive.txt"),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(live_resp2.status, IndexedSearchStatus::Completed);
    assert_eq!(live_resp2.candidates.len(), 1);

    vm.stop();
    listener.stop();
    pipeline.close();
}

// ---------------------------------------------------------------------------
// R5 Regression 3: UiServer AccessDenied / NotFound clears stale Success snapshot
// ---------------------------------------------------------------------------

#[test]
fn r5_uiserver_not_found_or_access_denied_clears_stale_success_snapshot_entries() {
    let tmp = TempDir::new().expect("tempdir");
    let db_dir = tmp.path().join("db");
    let target_dir = tmp.path().join("ephemeral_dir");
    fs::create_dir_all(&db_dir).expect("create db_dir");
    fs::create_dir_all(&target_dir).expect("create target_dir");
    fs::write(target_dir.join("stale_file.txt"), b"stale snapshot payload")
        .expect("write stale_file.txt");

    let target_u16 = to_u16(&target_dir.to_string_lossy());
    let db_utf8 = db_dir.join("ui_r5.db").to_string_lossy().into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let sid = current_session_id();
    let tok = unique_token("ui_r5");
    let pipe_name = format!(r"\\.\pipe\FastFiles.R5Ui.{tok}");
    let snap_prefix = format!(r"Local\FastFiles.R5UiSnap.{tok}");

    let snapshot_publisher = Arc::new(SnapshotPublisher::new());
    assert!(snapshot_publisher.start(sid, Some(&snap_prefix)));
    let watcher = Arc::new(DirectoryWatcher::new());
    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));
    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&snapshot_publisher),
        Arc::clone(&watcher),
        Arc::clone(&vm),
        Arc::clone(&crawler),
    ));
    assert!(server.start(sid, Some(&pipe_name)));

    let client = connect_pipe_client(&pipe_name);
    let deadline = Instant::now() + Duration::from_secs(6);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let ack_frame = read_ui_frame_timeout(&client, Duration::from_secs(3)).expect("SubscribeAck");
    assert_eq!(
        ack_frame.header.message_type,
        UiMessageType::SubscribeAck.to_u16()
    );
    let ack = SubscribeAckPayload::decode(&ack_frame.payload).expect("SubscribeAck decode");
    let base_prefix = String::from_utf16_lossy(&ack.section_name);
    assert!(
        read_mapped_snapshot_section(
            &format!("{base_prefix}.{}", ack.generation_id),
            ack.generation_id,
        )
        .is_some(),
        "SubscribeAck section prefix `{base_prefix}` must open initial generation {}",
        ack.generation_id
    );

    // 1) Initial RequestDirectory succeeds and populates snapshot with stale_file.txt.
    let req_dir = RequestDirectoryPayload {
        path: target_u16.clone(),
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &req_dir.encode().unwrap(),
        None,
        Some(deadline),
    ));

    let mut initial_gen = 0u64;
    let wait_initial = Instant::now() + Duration::from_secs(4);
    while Instant::now() < wait_initial {
        if let Some(msg) = read_ui_frame_timeout(&client, Duration::from_secs(2))
            && msg.header.message_type == UiMessageType::NewGeneration.to_u16()
        {
            let gp = NewGenerationPayload::decode(&msg.payload).unwrap();
            let sec = format!("{base_prefix}.{}", gp.generation_id);
            if let Some(snap) = read_mapped_snapshot_section(&sec, gp.generation_id)
                && let Some((_, dir)) = snap
                    .iter()
                    .find(|(p, _)| windows_path_equal_u16(p, &target_u16))
                && dir.status == DirectoryEnumerationStatus::Success
            {
                assert_eq!(dir.entries.len(), 1);
                assert_eq!(dir.entries[0].name, to_u16("stale_file.txt"));
                initial_gen = gp.generation_id;
                break;
            }
        }
    }
    assert_ne!(initial_gen, 0, "expected initial Success snapshot");

    // 2) Delete the directory from disk, then request it again.
    // Even if watcher fires or AccessDenied/NotFound is returned, RequestDirectory
    // MUST publish a new generation clearing the stale Success entries AND emit DirectoryError.
    fs::remove_dir_all(&target_dir).expect("remove target_dir");
    // Ensure watcher handle doesn't keep an old cached state; even if delete-pending
    // triggers AccessDenied on CreateFileW, process_directory_request must publish_snapshot()
    // with AccessDenied/NotFound and empty entries.
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &req_dir.encode().unwrap(),
        None,
        Some(deadline),
    ));

    let mut got_dir_error = false;
    let mut cleared_snapshot = false;
    let wait_cleared = Instant::now() + Duration::from_secs(5);
    while !(got_dir_error && cleared_snapshot) && Instant::now() < wait_cleared {
        if let Some(msg) = read_ui_frame_timeout(&client, Duration::from_secs(2)) {
            if msg.header.message_type == UiMessageType::DirectoryError.to_u16() {
                let err = DirectoryErrorPayload::decode(&msg.payload).unwrap();
                if windows_path_equal_u16(&err.path, &target_u16) {
                    assert!(matches!(
                        err.reason,
                        DirectoryErrorReason::NoLongerAvailable
                            | DirectoryErrorReason::AccessDenied
                    ));
                    got_dir_error = true;
                }
            } else if msg.header.message_type == UiMessageType::NewGeneration.to_u16() {
                let gp = NewGenerationPayload::decode(&msg.payload).unwrap();
                if gp.generation_id > initial_gen {
                    let sec = format!("{base_prefix}.{}", gp.generation_id);
                    if let Some(snap) = read_mapped_snapshot_section(&sec, gp.generation_id)
                        && let Some((_, dir)) = snap
                            .iter()
                            .find(|(p, _)| windows_path_equal_u16(p, &target_u16))
                        && matches!(
                            dir.status,
                            DirectoryEnumerationStatus::NotFound
                                | DirectoryEnumerationStatus::AccessDenied
                        )
                        && dir.entries.is_empty()
                    {
                        cleared_snapshot = true;
                    }
                }
            }
        }
    }
    assert!(
        got_dir_error,
        "expected DirectoryError for removed directory"
    );
    assert!(
        cleared_snapshot,
        "expected NewGeneration clearing stale Success snapshot entries"
    );

    drop(client);
    server.stop();
    watcher.unwatch_all();
    snapshot_publisher.stop();
    pipeline.close();
}

fn encode_scan_batch_v2_with_cursor(
    vol_id: VolumeId,
    cursor: &[u8],
    records: &[MftRecordV2],
) -> Vec<u8> {
    let hdr = ScanRecordBatchV2Header {
        volume_id: vol_id,
        record_count: records.len() as u32,
        resume_cursor_len: cursor.len() as u16,
        record_format_version: 2,
    };
    let mut payload = hdr.to_le_bytes().to_vec();
    payload.extend_from_slice(cursor);
    payload.extend_from_slice(&serialize_mft_batch_v2(records));
    payload
}

fn encode_scan_batch_v1_with_cursor(
    vol_id: VolumeId,
    cursor: &[u8],
    records: &[MftRecordV2],
) -> Vec<u8> {
    let hdr = ScanRecordBatchHeader {
        volume_id: vol_id,
        record_count: records.len() as u32,
        resume_cursor_len: cursor.len() as u16,
    };
    let mut payload = hdr.to_le_bytes().to_vec();
    payload.extend_from_slice(cursor);
    for rec in records {
        let v1 = MftRecordV1 {
            fixed: MftRecordFixedV1 {
                file_reference_number: rec.fixed.file_reference_number,
                parent_file_reference_number: rec.fixed.parent_file_reference_number,
                creation_time: rec.fixed.creation_time,
                last_modified_time: rec.fixed.last_modified_time,
                last_access_time: rec.fixed.last_access_time,
                size_bytes: rec.fixed.size_bytes,
                file_attributes: rec.fixed.file_attributes,
                file_name_length_chars: rec.fixed.file_name_length_chars,
            },
            file_name: rec.file_name.clone(),
        };
        payload.extend_from_slice(&v1.fixed.to_le_bytes());
        for &unit in &v1.file_name {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
    }
    payload
}

// ---------------------------------------------------------------------------
// V1 Regression: Middle batch failure freezes both cursors for V1 & V2,
// drains trailing C, resumes at A's safe cursor, and replays cleanly across restart.
// ---------------------------------------------------------------------------

#[test]
fn v1_middle_batch_failure_preserves_safe_cursor_for_v1_and_v2_through_restart() {
    use std::sync::atomic::AtomicUsize;

    for (tag, version) in [
        ("v1", ProtocolVersion { major: 2, minor: 0 }),
        ("v2", ProtocolVersion { major: 2, minor: 3 }),
    ] {
        let tmp = TempDir::new().expect("tempdir");
        let db_utf8 = tmp
            .path()
            .join(format!("v1_retry_{tag}.db"))
            .to_string_lossy()
            .into_owned();
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_utf8, None));

        let c_key = resolve_volume_key_for_drive_letter(b'C' as u16)
            .unwrap_or_else(|| VolumeKey::new([0x55; 16], 0x1122_3344));
        let expected_row = pipeline.resolve_volume(&c_key);
        assert_ne!(expected_row.0, 0);

        // Fail ONLY the 2nd apply_mft_batch call (batch B).
        let apply_calls = Arc::new(AtomicUsize::new(0));
        let apply_calls_inj = Arc::clone(&apply_calls);
        pipeline.set_volume_write_fault_injector(Some(Arc::new(move |boundary, _| {
            if boundary == VolumeWriteFaultBoundary::ApplyMftBatch {
                let n = apply_calls_inj.fetch_add(1, Ordering::AcqRel);
                return n == 1;
            }
            false
        })));

        let cursor_a = 100u64.to_le_bytes().to_vec();
        let cursor_b = 200u64.to_le_bytes().to_vec();
        let cursor_c = 300u64.to_le_bytes().to_vec();

        let batch_a = vec![
            make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "BatchDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                11,
                10,
                "batch_a_file.txt",
                10,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
        ];
        let batch_b = vec![make_mft_v2(
            12,
            10,
            "batch_b_file.txt",
            20,
            4096,
            K_FILE_ATTRIBUTE_ARCHIVE,
        )];
        let batch_c = vec![make_mft_v2(
            13,
            10,
            "batch_c_file.txt",
            30,
            4096,
            K_FILE_ATTRIBUTE_ARCHIVE,
        )];

        let retry_cursor_seen = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
        let retry_cursor_srv = Arc::clone(&retry_cursor_seen);
        let done_flag = Arc::new(AtomicBool::new(false));
        let done_srv = Arc::clone(&done_flag);

        let pipe_name = format!(r"\\.\pipe\FastFiles.V1Retry.{tag}.{}", unique_token(tag));
        let sd = build_current_user_pipe_security_descriptor().expect("pipe SD");
        let sa = sd.as_security_attributes();

        let cur_a = cursor_a.clone();
        let cur_b = cursor_b.clone();
        let cur_c = cursor_c.clone();
        let ba = batch_a.clone();
        let bb = batch_b.clone();
        let bc = batch_c.clone();
        let use_v2 = version.minor >= 3;
        let send_attempt_started = version.minor >= 3;

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(&pipe_name, Some(&sa), 4, move |server_pipe, shutdown| {
                let deadline = Instant::now() + Duration::from_secs(6);
                let hs = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(hs.header.message_type, MessageType::Handshake.to_u16());
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::HandshakeAck.to_u16(),
                    &HandshakeAckPayload {
                        negotiated_version: version,
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));

                let ev = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    ev.header.message_type,
                    MessageType::EnumerateVolumes.to_u16()
                );
                let vlist = VolumeList {
                    volumes: vec![VolumeInfo {
                        id: VolumeId(1),
                        drive_letter: b'C' as u16,
                    }],
                };
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::VolumeList.to_u16(),
                    &vlist.encode().unwrap(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));

                let send_batch = |cur: &[u8], recs: &[MftRecordV2]| {
                    let (msg_type, payload) = if use_v2 {
                        (
                            MessageType::ScanRecordBatchV2.to_u16(),
                            encode_scan_batch_v2_with_cursor(VolumeId(1), cur, recs),
                        )
                    } else {
                        (
                            MessageType::ScanRecordBatch.to_u16(),
                            encode_scan_batch_v1_with_cursor(VolumeId(1), cur, recs),
                        )
                    };
                    assert!(PipeFraming::write_frame_overlapped(
                        &server_pipe,
                        msg_type,
                        &payload,
                        Some(shutdown.as_ref()),
                        Some(deadline),
                    ));
                };

                // Attempt 1: initial StartVolumeScan with empty cursor.
                let start1 = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    start1.header.message_type,
                    MessageType::StartVolumeScan.to_u16()
                );
                let req1 = StartVolumeScanRequest::decode(&start1.payload).unwrap();
                assert!(req1.resume_cursor.is_empty());
                if send_attempt_started {
                    assert!(PipeFraming::write_frame_overlapped(
                        &server_pipe,
                        MessageType::ScanAttemptStarted.to_u16(),
                        &ScanAttemptStartedPayload {
                            volume_id: VolumeId(1),
                        }
                        .to_le_bytes(),
                        Some(shutdown.as_ref()),
                        Some(deadline),
                    ));
                }
                // Send A (commits), B (fails), C (must be drained without advancing cursor!).
                send_batch(&cur_a, &ba);
                send_batch(&cur_b, &bb);
                send_batch(&cur_c, &bc);
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanComplete.to_u16(),
                    &ScanCompletePayload {
                        volume_id: VolumeId(1),
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));

                // Attempt 2 (retry): MUST start from cursor A (100), NEVER cursor C (300)!
                let start2 = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    start2.header.message_type,
                    MessageType::StartVolumeScan.to_u16()
                );
                let req2 = StartVolumeScanRequest::decode(&start2.payload).unwrap();
                *retry_cursor_srv.lock() = req2.resume_cursor.clone();
                if send_attempt_started {
                    assert!(PipeFraming::write_frame_overlapped(
                        &server_pipe,
                        MessageType::ScanAttemptStarted.to_u16(),
                        &ScanAttemptStartedPayload {
                            volume_id: VolumeId(1),
                        }
                        .to_le_bytes(),
                        Some(shutdown.as_ref()),
                        Some(deadline),
                    ));
                }
                // Replay A (idempotent upsert) + B + C and complete cleanly.
                send_batch(&cur_a, &ba);
                send_batch(&cur_b, &bb);
                send_batch(&cur_c, &bc);
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanComplete.to_u16(),
                    &ScanCompletePayload {
                        volume_id: VolumeId(1),
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));

                let open_usn = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    open_usn.header.message_type,
                    MessageType::OpenUsnJournal.to_u16()
                );
                done_srv.store(true, Ordering::Release);

                drain_service_pipe_until_close(&server_pipe, &shutdown);
                // SAFETY: `server_pipe` is open and owned here.
                unsafe {
                    let _ = FlushFileBuffers(server_pipe.as_raw());
                    let _ = DisconnectNamedPipe(server_pipe.as_raw());
                }
            })
            .expect("start mock service");

        let conn = Arc::new(PrivilegedConnection::new());
        conn.set_control_pipe_name_for_testing(pipe_name);
        conn.set_service_identity_verifier_for_testing(Arc::new(|_| true));
        let vm = Arc::new(VolumeSessionManager::new(
            Arc::clone(&conn),
            Arc::clone(&pipeline),
        ));
        vm.set_retry_interval_for_testing(Duration::from_millis(50));
        vm.start(tmp.path().to_path_buf());

        let wait_until = Instant::now() + Duration::from_secs(6);
        while !done_flag.load(Ordering::Acquire) && Instant::now() < wait_until {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            done_flag.load(Ordering::Acquire),
            "retry scan did not complete for {tag}"
        );
        assert_eq!(
            *retry_cursor_seen.lock(),
            cursor_a,
            "{tag}: retry MUST resume at cursor A, not cursor C!"
        );

        vm.stop();
        listener.stop();
        pipeline.close();

        // Reopen fresh IndexPipeline from disk (process restart) and verify all 3 files exist
        // with zero duplicate rows and scan_complete == true.
        let restarted = IndexPipeline::new();
        assert!(restarted.open(&db_utf8, None));
        let row2 = restarted.resolve_volume(&c_key);
        let meta = restarted
            .get_volume_metadata(row2)
            .expect("restarted volume meta");
        assert!(meta.scan_complete, "{tag}: scan_complete after restart");
        for fname in ["batch_a_file.txt", "batch_b_file.txt", "batch_c_file.txt"] {
            let resp = restarted.search_indexed(
                &IndexedSearchRequest {
                    request_id: 1,
                    scope: 3,
                    sort_field: 0,
                    descending: false,
                    max_results: 16,
                    query: to_u16(fname),
                    scope_path: Vec::new(),
                },
                None,
                None,
            );
            assert_eq!(resp.status, IndexedSearchStatus::Completed);
            assert_eq!(
                resp.candidates.len(),
                1,
                "{tag}: expected exactly 1 entry for {fname}, got {}",
                resp.candidates.len()
            );
        }
        restarted.close();
    }
}

// ---------------------------------------------------------------------------
// V1/V2 Regressions: Cursor write failure, completion write refused, and
// partial reconciliation failures (enumeration + chunk removal).
// ---------------------------------------------------------------------------

#[test]
fn v1_v2_cursor_write_failure_completion_refusal_and_partial_reconciliation() {
    use std::sync::atomic::AtomicUsize;

    // Part A: Completion write refused prevents scan_complete & OpenUsnJournal until retry succeeds.
    {
        let tmp = TempDir::new().expect("tempdir");
        let db_utf8 = tmp
            .path()
            .join("v2_complete_refused.db")
            .to_string_lossy()
            .into_owned();
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_utf8, None));

        let c_key = resolve_volume_key_for_drive_letter(b'C' as u16)
            .unwrap_or_else(|| VolumeKey::new([0x66; 16], 0x5566_7788));
        let expected_row = pipeline.resolve_volume(&c_key);

        // Fail first MarkScanComplete AND fail second SetScanCursor (batch B) to exercise both!
        let cursor_calls = Arc::new(AtomicUsize::new(0));
        let complete_calls = Arc::new(AtomicUsize::new(0));
        let cc_inj = Arc::clone(&cursor_calls);
        let mc_inj = Arc::clone(&complete_calls);
        pipeline.set_volume_write_fault_injector(Some(Arc::new(
            move |boundary, _| match boundary {
                VolumeWriteFaultBoundary::SetScanCursor => {
                    cc_inj.fetch_add(1, Ordering::AcqRel) == 1
                }
                VolumeWriteFaultBoundary::MarkScanComplete => {
                    mc_inj.fetch_add(1, Ordering::AcqRel) == 0
                }
                _ => false,
            },
        )));

        let cursor_a = 10u64.to_le_bytes().to_vec();
        let cursor_b = 20u64.to_le_bytes().to_vec();
        let cursor_a_srv = cursor_a.clone();
        let cursor_b_srv = cursor_b.clone();

        let retry_cursors = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
        let rc_srv = Arc::clone(&retry_cursors);
        let completed_ok = Arc::new(AtomicBool::new(false));
        let ok_srv = Arc::clone(&completed_ok);

        let pipe_name = format!(r"\\.\pipe\FastFiles.V2Refuse.{}", unique_token("refuse"));
        let sd = build_current_user_pipe_security_descriptor().expect("pipe SD");
        let sa = sd.as_security_attributes();

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(&pipe_name, Some(&sa), 4, move |server_pipe, shutdown| {
                let deadline = Instant::now() + Duration::from_secs(8);
                let _ = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::HandshakeAck.to_u16(),
                    &HandshakeAckPayload {
                        negotiated_version: ProtocolVersion { major: 2, minor: 3 },
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                let _ = read_svc_frame(&server_pipe, &shutdown, deadline);
                let vlist = VolumeList {
                    volumes: vec![VolumeInfo {
                        id: VolumeId(1),
                        drive_letter: b'C' as u16,
                    }],
                };
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::VolumeList.to_u16(),
                    &vlist.encode().unwrap(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));

                // Attempt 1: A (cursor 10 ok), B (cursor 20 write fails -> freezes at 10) -> ScanComplete.
                let s1 = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    s1.header.message_type,
                    MessageType::StartVolumeScan.to_u16()
                );
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanAttemptStarted.to_u16(),
                    &ScanAttemptStartedPayload {
                        volume_id: VolumeId(1),
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                let ba = encode_scan_batch_v2_with_cursor(
                    VolumeId(1),
                    &cursor_a_srv,
                    &[
                        make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                        make_mft_v2(10, 5, "Dir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                        make_mft_v2(11, 10, "a.txt", 10, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
                    ],
                );
                let bb = encode_scan_batch_v2_with_cursor(
                    VolumeId(1),
                    &cursor_b_srv,
                    &[make_mft_v2(
                        12,
                        10,
                        "b.txt",
                        20,
                        4096,
                        K_FILE_ATTRIBUTE_ARCHIVE,
                    )],
                );
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanRecordBatchV2.to_u16(),
                    &ba,
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanRecordBatchV2.to_u16(),
                    &bb,
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanComplete.to_u16(),
                    &ScanCompletePayload {
                        volume_id: VolumeId(1),
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));

                // Attempt 2: MUST be StartVolumeScan (NOT OpenUsnJournal!) resuming at cursor 10.
                // On attempt 2, batches succeed, then ScanComplete hits MarkScanComplete refusal!
                let s2 = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    s2.header.message_type,
                    MessageType::StartVolumeScan.to_u16()
                );
                rc_srv.lock().push(
                    StartVolumeScanRequest::decode(&s2.payload)
                        .unwrap()
                        .resume_cursor,
                );
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanAttemptStarted.to_u16(),
                    &ScanAttemptStartedPayload {
                        volume_id: VolumeId(1),
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanRecordBatchV2.to_u16(),
                    &bb,
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanComplete.to_u16(),
                    &ScanCompletePayload {
                        volume_id: VolumeId(1),
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));

                // Attempt 3: Because MarkScanComplete failed on Attempt 2, next frame MUST be
                // StartVolumeScan (recovery), NOT OpenUsnJournal!
                let s3 = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    s3.header.message_type,
                    MessageType::StartVolumeScan.to_u16(),
                    "refused MarkScanComplete must schedule recovery instead of OpenUsnJournal"
                );
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanAttemptStarted.to_u16(),
                    &ScanAttemptStartedPayload {
                        volume_id: VolumeId(1),
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::ScanComplete.to_u16(),
                    &ScanCompletePayload {
                        volume_id: VolumeId(1),
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));

                // NOW MarkScanComplete succeeds -> OpenUsnJournal is finally sent!
                let open_usn = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    open_usn.header.message_type,
                    MessageType::OpenUsnJournal.to_u16()
                );
                ok_srv.store(true, Ordering::Release);

                drain_service_pipe_until_close(&server_pipe, &shutdown);
                // SAFETY: `server_pipe` is owned here.
                unsafe {
                    let _ = FlushFileBuffers(server_pipe.as_raw());
                    let _ = DisconnectNamedPipe(server_pipe.as_raw());
                }
            })
            .expect("start mock service");

        let conn = Arc::new(PrivilegedConnection::new());
        conn.set_control_pipe_name_for_testing(pipe_name);
        conn.set_service_identity_verifier_for_testing(Arc::new(|_| true));
        let vm = Arc::new(VolumeSessionManager::new(
            Arc::clone(&conn),
            Arc::clone(&pipeline),
        ));
        vm.set_retry_interval_for_testing(Duration::from_millis(40));
        vm.start(tmp.path().to_path_buf());

        let deadline = Instant::now() + Duration::from_secs(8);
        while !completed_ok.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(completed_ok.load(Ordering::Acquire));
        assert_eq!(retry_cursors.lock()[0], cursor_a);
        assert!(
            pipeline
                .get_volume_metadata(expected_row)
                .unwrap()
                .scan_complete
        );

        vm.stop();
        listener.stop();
        pipeline.close();
    }

    // Part B: Partial reconciliation (enumeration failure & chunk removal failure) leaves
    // last_reconciliation_time unchanged, clears active pass, and next full pass converges.
    {
        let tmp = TempDir::new().expect("tempdir");
        let db_utf8 = tmp
            .path()
            .join("v2_partial_reconcile.db")
            .to_string_lossy()
            .into_owned();
        let pipeline = IndexPipeline::new();
        assert!(pipeline.open(&db_utf8, None));
        let key = VolumeKey::new([0x77; 16], 0x9988_7766);
        let vol_id = pipeline.resolve_volume(&key);
        assert!(pipeline.set_volume_available(vol_id, true, 1));
        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        assert!(pipeline.set_last_reconciliation_time(vol_id, 12_345));

        let mut initial = vec![
            make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "KeepDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                11,
                10,
                "keep_alive.txt",
                100,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
        ];
        // Add 25 stale files (and keep `keep_alive.txt`).
        for i in 0..25u64 {
            initial.push(make_mft_v2(
                100 + i,
                10,
                &format!("stale_{i:02}.txt"),
                50,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ));
        }
        assert!(pipeline.apply_mft_batch_v2(vol_id, &initial));
        assert!(pipeline.mark_scan_complete(vol_id));

        // 1. Enumeration failure returns EnumerationFailed, clears active pass, leaves timestamp unchanged.
        pipeline.begin_reconciliation_pass(vol_id);
        assert!(pipeline.apply_mft_batch_v2(vol_id, &initial[..3]));
        pipeline.set_volume_write_fault_injector(Some(Arc::new(|b, _| {
            b == VolumeWriteFaultBoundary::ReconciliationEnumIds
        })));
        assert_eq!(
            pipeline.finish_reconciliation_pass(vol_id),
            ReconciliationPassOutcome::EnumerationFailed
        );
        assert!(!pipeline.is_reconciliation_pass_active(vol_id));
        assert_eq!(
            pipeline
                .get_volume_metadata(vol_id)
                .unwrap()
                .last_reconciliation_time,
            12_345
        );

        // 2. Removal chunk failure returns RemovalFailed, leaves untouched entries intact and timestamp unchanged.
        pipeline.set_volume_write_fault_injector(Some(Arc::new(|b, _| {
            b == VolumeWriteFaultBoundary::ReconciliationRemoveChunk { chunk_index: 0 }
        })));
        pipeline.begin_reconciliation_pass(vol_id);
        assert!(pipeline.apply_mft_batch_v2(vol_id, &initial[..3]));
        assert_eq!(
            pipeline.finish_reconciliation_pass(vol_id),
            ReconciliationPassOutcome::RemovalFailed {
                committed_removals: 0
            }
        );
        assert!(!pipeline.is_reconciliation_pass_active(vol_id));
        assert_eq!(
            pipeline
                .get_volume_metadata(vol_id)
                .unwrap()
                .last_reconciliation_time,
            12_345
        );

        // 3. Next complete pass converges cleanly and removes all 25 stale files while keeping keep_alive.txt.
        pipeline.set_volume_write_fault_injector(None);
        pipeline.begin_reconciliation_pass(vol_id);
        assert!(pipeline.apply_mft_batch_v2(vol_id, &initial[..3]));
        assert_eq!(
            pipeline.finish_reconciliation_pass(vol_id),
            ReconciliationPassOutcome::Completed
        );
        let stale_resp = pipeline.search_indexed(
            &IndexedSearchRequest {
                request_id: 1,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 32,
                query: to_u16("stale_"),
                scope_path: Vec::new(),
            },
            None,
            None,
        );
        assert!(stale_resp.candidates.is_empty());
        let keep_resp = pipeline.search_indexed(
            &IndexedSearchRequest {
                request_id: 2,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 32,
                query: to_u16("keep_alive.txt"),
                scope_path: Vec::new(),
            },
            None,
            None,
        );
        assert_eq!(keep_resp.candidates.len(), 1);
        pipeline.close();
    }
}

const K_USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
const K_USN_REASON_FILE_DELETE: u32 = 0x0000_0200;

fn encode_journal_batch_v2(
    volume_id: VolumeId,
    latest_usn: u64,
    records: &[UsnDeltaV2],
) -> Vec<u8> {
    let (body, count) = serialize_usn_delta_v2_batch(records);
    let hdr = JournalRecordBatchV2Header {
        volume_id,
        record_count: count,
        latest_usn,
        record_format_version: 2,
    };
    let mut payload = Vec::with_capacity(JournalRecordBatchV2Header::WIRE_SIZE + body.len());
    payload.extend_from_slice(&hdr.to_le_bytes());
    payload.extend_from_slice(&body);
    payload
}

fn encode_journal_batch_v3(
    volume_id: VolumeId,
    latest_usn: u64,
    records: &[UsnDeltaV3],
) -> Vec<u8> {
    let (body, count) = serialize_usn_delta_v3_batch(records);
    let hdr = JournalRecordBatchV3Header {
        volume_id,
        record_count: count,
        latest_usn,
        record_format_version: 3,
    };
    let mut payload = Vec::with_capacity(JournalRecordBatchV3Header::WIRE_SIZE + body.len());
    payload.extend_from_slice(&hdr.to_le_bytes());
    payload.extend_from_slice(&body);
    payload
}

fn make_usn_v2(frn: u64, parent: u64, usn: u64, reason: u32, name: &str, size: u64) -> UsnDeltaV2 {
    let u16_name = to_u16(name);
    UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            usn,
            file_reference_number: frn,
            parent_file_reference_number: parent,
            reason,
            timestamp: 1000,
            creation_time: 1000,
            last_modified_time: 2000,
            last_access_time: 2000,
            size_bytes: size,
            file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
            field_mask: K_USN_FIELD_MASK_V2,
            file_name_length_chars: u16_name.len() as u16,
        },
        file_name: u16_name,
    }
}

fn make_usn_v3(
    frn: u64,
    parent: u64,
    usn: u64,
    reason: u32,
    name: &str,
    size: u64,
    alloc: u64,
) -> UsnDeltaV3 {
    let u16_name = to_u16(name);
    UsnDeltaV3 {
        fixed: UsnDeltaFixedV3 {
            usn,
            file_reference_number: frn,
            parent_file_reference_number: parent,
            reason,
            timestamp: 1000,
            creation_time: 1000,
            last_modified_time: 2000,
            last_access_time: 2000,
            size_bytes: size,
            allocated_size_bytes: alloc,
            file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
            field_mask: K_USN_FIELD_MASK_ALL,
            file_name_length_chars: u16_name.len() as u16,
        },
        file_name: u16_name,
    }
}

/// J1 regression: fake service injects failure before and after `UsnJournalOpened`, verifies
/// engine never stays stuck with a dead reader, ignores late frames for paused/disabled/removed
/// volumes, enforces capped retry backoff, and restores a single live reader on recovery.
#[test]
fn j1_fake_service_journal_failures_liveness_pause_late_frames_and_capped_backoff() {
    use ff_protocol::ui_protocol::VolumeStatusFlags;

    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp
        .path()
        .join("j1_liveness.db")
        .to_string_lossy()
        .into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let c_key = resolve_volume_key_for_drive_letter(b'C' as u16)
        .unwrap_or_else(|| VolumeKey::new([0xC1; 16], 0xCAFE_0001));
    let vol_row = pipeline.resolve_volume(&c_key);
    assert!(pipeline.set_volume_available(vol_row, true, 1));
    assert!(pipeline.apply_mft_batch_v2(
        vol_row,
        &[
            make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "Docs", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(11, 10, "seed.txt", 10, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_row));
    assert!(pipeline.set_journal_position(vol_row, 700, 100));

    let pipe_name = format!(r"\\.\pipe\FastFiles.J1.Liveness.{}", unique_token("j1"));
    let sd = build_current_user_pipe_security_descriptor().expect("pipe SD");
    let sa = sd.as_security_attributes();

    let stage = Arc::new(AtomicU64::new(0));
    let stage_srv = Arc::clone(&stage);
    let open_count = Arc::new(AtomicU64::new(0));
    let open_count_srv = Arc::clone(&open_count);
    let pause_ready = Arc::new(AtomicBool::new(false));
    let pause_ready_srv = Arc::clone(&pause_ready);
    let late_frames_sent = Arc::new(AtomicBool::new(false));
    let late_frames_sent_srv = Arc::clone(&late_frames_sent);

    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&pipe_name, Some(&sa), 4, move |server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(10);
            let hs = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(hs.header.message_type, MessageType::Handshake.to_u16());
            let ack = HandshakeAckPayload {
                negotiated_version: ProtocolVersion::new(2, 3),
            };
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::HandshakeAck.to_u16(),
                &ack.to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            let ev = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                ev.header.message_type,
                MessageType::EnumerateVolumes.to_u16()
            );
            let vlist = VolumeList {
                volumes: vec![VolumeInfo {
                    id: VolumeId(1),
                    drive_letter: b'C' as u16,
                }],
            };
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::VolumeList.to_u16(),
                &vlist.encode().unwrap(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            // 1. Open #1: inject failure BEFORE UsnJournalOpened (e.g. setup/geometry failure).
            let open1 = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                open1.header.message_type,
                MessageType::OpenUsnJournal.to_u16()
            );
            open_count_srv.fetch_add(1, Ordering::AcqRel);
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalResumeInvalid.to_u16(),
                &JournalResumeInvalidPayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            // Engine immediately reconciles (first failure -> StartVolumeScan).
            let recon1 = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                recon1.header.message_type,
                MessageType::StartVolumeScan.to_u16()
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanAttemptStarted.to_u16(),
                &ScanAttemptStartedPayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let scan_batch = encode_scan_batch_v2(
                VolumeId(1),
                &[
                    make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                    make_mft_v2(10, 5, "Docs", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                    make_mft_v2(11, 10, "seed.txt", 10, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
                ],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanRecordBatchV2.to_u16(),
                &scan_batch,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanComplete.to_u16(),
                &ScanCompletePayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            // 2. Open #2: acknowledge UsnJournalOpened, then inject post-open read/panic failure!
            let open2 = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                open2.header.message_type,
                MessageType::OpenUsnJournal.to_u16()
            );
            open_count_srv.fetch_add(1, Ordering::AcqRel);
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &UsnJournalOpenedPayload {
                    volume_id: VolumeId(1),
                    journal_id: JournalId(700),
                    current_usn: 300,
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            // Unexpected post-open loss: service notifies JournalResumeInvalid.
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalResumeInvalid.to_u16(),
                &JournalResumeInvalidPayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            stage_srv.store(1, Ordering::Release);

            // Because this is a repeated journal failure without committed progress, engine backs
            // off instead of spinning immediately; after backoff it retries StartVolumeScan.
            let recon2 = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                recon2.header.message_type,
                MessageType::StartVolumeScan.to_u16()
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanAttemptStarted.to_u16(),
                &ScanAttemptStartedPayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanRecordBatchV2.to_u16(),
                &scan_batch,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanComplete.to_u16(),
                &ScanCompletePayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));

            // 3. Open #3 succeeds and commits a live V3 batch (resets backoff).
            let open3 = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                open3.header.message_type,
                MessageType::OpenUsnJournal.to_u16()
            );
            open_count_srv.fetch_add(1, Ordering::AcqRel);
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &UsnJournalOpenedPayload {
                    volume_id: VolumeId(1),
                    journal_id: JournalId(700),
                    current_usn: 400,
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let live_batch = encode_journal_batch_v3(
                VolumeId(1),
                400,
                &[make_usn_v3(
                    12,
                    10,
                    350,
                    K_USN_REASON_FILE_CREATE,
                    "recovered.txt",
                    99,
                    4096,
                )],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalRecordBatchV3.to_u16(),
                &live_batch,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            stage_srv.store(2, Ordering::Release);

            // 4. Wait for client to pause C:, expect CloseUsnJournal, then inject late stale
            //    UsnJournalOpened + JournalRecordBatchV3 frames which MUST be ignored!
            let close_frame = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                close_frame.header.message_type,
                MessageType::CloseUsnJournal.to_u16()
            );
            pause_ready_srv.store(true, Ordering::Release);

            let late_batch = encode_journal_batch_v3(
                VolumeId(1),
                999,
                &[make_usn_v3(
                    13,
                    10,
                    900,
                    K_USN_REASON_FILE_CREATE,
                    "stale_while_paused.txt",
                    77,
                    4096,
                )],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalRecordBatchV3.to_u16(),
                &late_batch,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            late_frames_sent_srv.store(true, Ordering::Release);

            drain_service_pipe_until_close(&server_pipe, &shutdown);
            // SAFETY: `server_pipe` is an open server pipe handle owned by this worker.
            unsafe {
                let _ = FlushFileBuffers(server_pipe.as_raw());
                let _ = DisconnectNamedPipe(server_pipe.as_raw());
            }
        })
        .expect("start mock service");

    let conn = Arc::new(PrivilegedConnection::new());
    conn.set_control_pipe_name_for_testing(pipe_name);
    conn.set_service_identity_verifier_for_testing(Arc::new(|_| true));
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    vm.set_retry_interval_for_testing(Duration::from_millis(80));
    vm.start(tmp.path().to_path_buf());

    // Wait for stage 1 (post-open failure triggered backoff) -> observe degraded status & non-active journal.
    let wait1 = Instant::now() + Duration::from_secs(5);
    while stage.load(Ordering::Acquire) < 1 && Instant::now() < wait1 {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(stage.load(Ordering::Acquire), 1);

    // Wait for stage 2 (backed-off reconciliation completed, Open #3 succeeded, recovered.txt committed).
    let wait2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait2 {
        if stage.load(Ordering::Acquire) >= 2
            && let Some(snap) = vm.session_journal_state_for_testing(VolumeId(1))
            && snap.journal_active
            && snap.last_usn == 400
            && snap.journal_retry_attempts == 0
        {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let snap = vm
        .session_journal_state_for_testing(VolumeId(1))
        .expect("session snapshot");
    assert!(snap.journal_active);
    assert!(!snap.journal_opening);
    assert_eq!(snap.last_usn, 400);
    assert_eq!(snap.journal_retry_attempts, 0);
    assert_eq!(open_count.load(Ordering::Acquire), 3);

    // Pause C: -> late JournalRecordBatchV3 sent after pause MUST be ignored (neither file nor USN 999 persisted).
    vm.set_volume_paused(b'C' as u16, true);
    let wait_late = Instant::now() + Duration::from_secs(3);
    while !late_frames_sent.load(Ordering::Acquire) && Instant::now() < wait_late {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(pause_ready.load(Ordering::Acquire));
    assert!(late_frames_sent.load(Ordering::Acquire));
    thread::sleep(Duration::from_millis(80));

    let paused_snap = vm
        .session_journal_state_for_testing(VolumeId(1))
        .expect("paused snapshot");
    assert!(!paused_snap.journal_active);
    assert_eq!(paused_snap.last_usn, 400);
    let meta = pipeline.get_volume_metadata(vol_row).unwrap();
    assert_eq!(meta.resume_usn, 400);
    let stale_hits = pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 16,
            query: to_u16("stale_while_paused.txt"),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert!(
        stale_hits.candidates.is_empty(),
        "late batch for paused volume must be ignored"
    );
    let statuses = vm.get_volume_statuses();
    assert!(
        statuses
            .iter()
            .any(|s| s.drive_letter == b'C' && (s.flags & VolumeStatusFlags::PAUSED.bits()) != 0)
    );

    vm.stop();
    listener.stop();
    pipeline.close();
}

/// J2/J3 boundary restart test across both V2 and V3 record paths:
/// 1. First open advertising tail 5000 then disconnecting before backlog -> restart replays from 0.
/// 2. Split batches (intermediate boundary 1200, disconnect before final 2000) -> restart replays
///    from 1200 idempotently without skipping remaining records, then advances to continuation 2000.
/// 3. Filtered empty tail (0 records, latest_usn = 2500) -> durable resume_usn advances to 2500.
/// 4. Matching journal reconnect -> preserves persisted 2500 (never clobbers with higher tail).
/// 5. Durable `SetJournalPosition` write failure -> in-memory `last_usn` does not advance; restart
///    replays from last durable checkpoint without losing or regressing committed entries.
/// 6. Journal ID replacement interrupted before reconciliation completes -> durable `scan_complete = 0`
///    forces reconciliation on restart; final committed entries match a clean scan.
#[test]
fn j2_j3_backlog_split_batches_replacement_write_failure_filtered_tail_and_restart() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("j2_j3_restart.db");
    let db_utf8 = db_path.to_string_lossy().into_owned();
    let c_key = resolve_volume_key_for_drive_letter(b'C' as u16)
        .unwrap_or_else(|| VolumeKey::new([0xD2; 16], 0xBEEF_2026));

    // Seed initial completed scan with no journal_id yet (first open scenario).
    let expected_row = {
        let seed = IndexPipeline::new();
        assert!(seed.open(&db_utf8, None));
        let row = seed.resolve_volume(&c_key);
        assert!(seed.set_volume_available(row, true, 1));
        assert!(seed.apply_mft_batch_v2(
            row,
            &[
                make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                make_mft_v2(10, 5, "Work", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                make_mft_v2(11, 10, "base.txt", 100, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
            ],
        ));
        assert!(seed.mark_scan_complete(row));
        seed.close();
        row
    };

    type FaultFn = Arc<
        dyn Fn(VolumeWriteFaultBoundary, ff_indexstore::identity::VolumeRowId) -> bool
            + Send
            + Sync,
    >;
    type WaitPred = Box<dyn Fn(&IndexPipeline, &VolumeSessionManager) -> bool>;
    type SvcHandler = Box<dyn Fn(OwnedHandle, Arc<ff_ipc::handle::EventGuard>) + Send + Sync>;

    // Helper to run one full engine session against a scripted fake service handler.
    let run_session = |protocol: ProtocolVersion,
                       fault_fn: Option<FaultFn>,
                       wait_pred: WaitPred,
                       handler: SvcHandler| {
        let pipe_name = format!(r"\\.\pipe\FastFiles.J2J3.{}", unique_token("j2"));
        let sd = build_current_user_pipe_security_descriptor().expect("pipe SD");
        let sa = sd.as_security_attributes();
        let listener = PipeListener::new();
        let handler = Arc::new(handler);
        let h_srv = Arc::clone(&handler);
        listener
            .start_with_shutdown(&pipe_name, Some(&sa), 2, move |server_pipe, shutdown| {
                let deadline = Instant::now() + Duration::from_secs(5);
                let hs = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(hs.header.message_type, MessageType::Handshake.to_u16());
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::HandshakeAck.to_u16(),
                    &HandshakeAckPayload {
                        negotiated_version: protocol,
                    }
                    .to_le_bytes(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                let ev = read_svc_frame(&server_pipe, &shutdown, deadline);
                assert_eq!(
                    ev.header.message_type,
                    MessageType::EnumerateVolumes.to_u16()
                );
                let vlist = VolumeList {
                    volumes: vec![VolumeInfo {
                        id: VolumeId(1),
                        drive_letter: b'C' as u16,
                    }],
                };
                assert!(PipeFraming::write_frame_overlapped(
                    &server_pipe,
                    MessageType::VolumeList.to_u16(),
                    &vlist.encode().unwrap(),
                    Some(shutdown.as_ref()),
                    Some(deadline),
                ));
                h_srv(server_pipe, shutdown);
            })
            .expect("start listener");

        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_utf8, None));
        if let Some(f) = fault_fn {
            pipeline.set_volume_write_fault_injector(Some(f));
        }
        let conn = Arc::new(PrivilegedConnection::new());
        conn.set_control_pipe_name_for_testing(pipe_name);
        conn.set_service_identity_verifier_for_testing(Arc::new(|_| true));
        let vm = Arc::new(VolumeSessionManager::new(
            Arc::clone(&conn),
            Arc::clone(&pipeline),
        ));
        vm.set_retry_interval_for_testing(Duration::from_millis(60));
        vm.start(tmp.path().to_path_buf());

        let until = Instant::now() + Duration::from_secs(5);
        while !wait_pred(&pipeline, &vm) && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(wait_pred(&pipeline, &vm), "session condition timed out");

        vm.stop();
        listener.stop();
        pipeline.close();
    };

    // Session 1 (V2.2): First open advertises current_usn = 5000 then disconnects BEFORE backlog!
    run_session(
        ProtocolVersion::new(2, 2),
        None,
        Box::new(move |p, _vm| {
            p.get_volume_metadata(expected_row)
                .is_some_and(|m| m.journal_id == Some(1001))
        }),
        Box::new(|server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let open = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                open.header.message_type,
                MessageType::OpenUsnJournal.to_u16()
            );
            let req = OpenUsnJournalRequest::decode(&open.payload).unwrap();
            assert_eq!(req.resume_usn, 0);
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &UsnJournalOpenedPayload {
                    volume_id: VolumeId(1),
                    journal_id: JournalId(1001),
                    current_usn: 5000,
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            drain_service_pipe_until_close(&server_pipe, &shutdown);
        }),
    );

    // Verify durable resume_usn stayed 0 (NOT 5000!) after interrupted opening.
    {
        let check = IndexPipeline::new();
        assert!(check.open(&db_utf8, None));
        let meta = check.get_volume_metadata(expected_row).unwrap();
        assert_eq!(meta.journal_id, Some(1001));
        assert_eq!(meta.resume_usn, 0);
        check.close();
    }

    // Session 2 (V2.2): Restart replays from resume_usn = 0; deliver ONLY intermediate split chunk
    // (latest_usn = 1200) via V2 batch then disconnect before final chunk!
    run_session(
        ProtocolVersion::new(2, 2),
        None,
        Box::new(move |p, _vm| {
            p.get_volume_metadata(expected_row)
                .is_some_and(|m| m.resume_usn == 1200)
        }),
        Box::new(|server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let open = read_svc_frame(&server_pipe, &shutdown, deadline);
            let req = OpenUsnJournalRequest::decode(&open.payload).unwrap();
            assert_eq!(
                req.resume_usn, 0,
                "restart must replay uncovered backlog from 0"
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &UsnJournalOpenedPayload {
                    volume_id: VolumeId(1),
                    journal_id: JournalId(1001),
                    current_usn: 5000,
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let chunk1 = encode_journal_batch_v2(
                VolumeId(1),
                1200,
                &[
                    make_usn_v2(20, 10, 1100, K_USN_REASON_FILE_CREATE, "chunk1_a.txt", 11),
                    make_usn_v2(21, 10, 1200, K_USN_REASON_FILE_CREATE, "chunk1_b.txt", 22),
                ],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalRecordBatchV2.to_u16(),
                &chunk1,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            drain_service_pipe_until_close(&server_pipe, &shutdown);
        }),
    );

    // Session 3 (V2.3): Matching journal reconnect resumes at 1200 (never clobbered by current_usn 4000),
    // replays inclusive boundary record 1200 idempotently + final chunk advancing to continuation 2000,
    // plus empty filtered tail advancing to 2500!
    run_session(
        ProtocolVersion::new(2, 3),
        None,
        Box::new(move |p, _vm| {
            p.get_volume_metadata(expected_row)
                .is_some_and(|m| m.resume_usn == 2500)
        }),
        Box::new(|server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let open = read_svc_frame(&server_pipe, &shutdown, deadline);
            let req = OpenUsnJournalRequest::decode(&open.payload).unwrap();
            assert_eq!(req.resume_usn, 1200);
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &UsnJournalOpenedPayload {
                    volume_id: VolumeId(1),
                    journal_id: JournalId(1001),
                    current_usn: 4000,
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            // Inclusive boundary re-delivery (FRN 21 @ 1200) + remaining chunk2 record (FRN 22 @ 1500),
            // final chunk advances to buffer continuation 2000.
            let chunk2 = encode_journal_batch_v3(
                VolumeId(1),
                2000,
                &[
                    make_usn_v3(
                        21,
                        10,
                        1200,
                        K_USN_REASON_FILE_CREATE,
                        "chunk1_b.txt",
                        22,
                        4096,
                    ),
                    make_usn_v3(
                        22,
                        10,
                        1500,
                        K_USN_REASON_FILE_CREATE,
                        "chunk2_c.txt",
                        33,
                        4096,
                    ),
                ],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalRecordBatchV3.to_u16(),
                &chunk2,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            // Empty filtered tail checkpoint advancing to 2500.
            let empty_tail = encode_journal_batch_v3(VolumeId(1), 2500, &[]);
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalRecordBatchV3.to_u16(),
                &empty_tail,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            drain_service_pipe_until_close(&server_pipe, &shutdown);
        }),
    );

    // Session 4 (V2.3): Inject durable `SetJournalPosition` failure on batch @ 3000 ->
    // `session.last_usn` MUST NOT advance to 3000, journal closes, durable resume_usn stays 2500.
    let fault_fired = Arc::new(AtomicBool::new(false));
    let fault_fired_cb = Arc::clone(&fault_fired);
    run_session(
        ProtocolVersion::new(2, 3),
        Some(Arc::new(move |boundary, _row| {
            if boundary == VolumeWriteFaultBoundary::SetJournalPosition {
                fault_fired_cb.store(true, Ordering::Release);
                true
            } else {
                false
            }
        })),
        Box::new(move |_p, vm| {
            fault_fired.load(Ordering::Acquire)
                && vm
                    .session_journal_state_for_testing(VolumeId(1))
                    .is_some_and(|s| !s.journal_active && s.last_usn == 2500)
        }),
        Box::new(|server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let open = read_svc_frame(&server_pipe, &shutdown, deadline);
            let req = OpenUsnJournalRequest::decode(&open.payload).unwrap();
            assert_eq!(req.resume_usn, 2500);
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &UsnJournalOpenedPayload {
                    volume_id: VolumeId(1),
                    journal_id: JournalId(1001),
                    current_usn: 3000,
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let b = encode_journal_batch_v3(
                VolumeId(1),
                3000,
                &[make_usn_v3(
                    23,
                    10,
                    2900,
                    K_USN_REASON_FILE_CREATE,
                    "write_fail_replay.txt",
                    44,
                    4096,
                )],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalRecordBatchV3.to_u16(),
                &b,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let close = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                close.header.message_type,
                MessageType::CloseUsnJournal.to_u16()
            );
            drain_service_pipe_until_close(&server_pipe, &shutdown);
        }),
    );

    // Session 5 (V2.3): Journal ID replacement (1001 -> 2002) interrupted BEFORE reconciliation
    // completes! Verify SQLite has `scan_complete = 0` and `journal_id = None` (cannot mistake
    // incomplete replacement baseline for completed coverage).
    run_session(
        ProtocolVersion::new(2, 3),
        None,
        Box::new(move |p, vm| {
            p.get_volume_metadata(expected_row)
                .is_some_and(|m| !m.scan_complete && m.journal_id.is_none() && m.resume_usn == 0)
                && vm
                    .session_journal_state_for_testing(VolumeId(1))
                    .is_some_and(|s| s.reconciling)
        }),
        Box::new(|server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let open = read_svc_frame(&server_pipe, &shutdown, deadline);
            let req = OpenUsnJournalRequest::decode(&open.payload).unwrap();
            assert_eq!(req.resume_usn, 2500);
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &UsnJournalOpenedPayload {
                    volume_id: VolumeId(1),
                    journal_id: JournalId(2002),
                    current_usn: 800,
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let close = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                close.header.message_type,
                MessageType::CloseUsnJournal.to_u16()
            );
            let scan = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                scan.header.message_type,
                MessageType::StartVolumeScan.to_u16()
            );
            // Disconnect before sending ScanComplete!
            drain_service_pipe_until_close(&server_pipe, &shutdown);
        }),
    );

    // Session 6 (V2.3): Restart after interrupted journal-ID replacement MUST start a full scan
    // (NOT OpenUsnJournal!), complete it, open journal 2002, and apply final V3 delete+create so
    // the restarted DB matches a clean scan 1:1.
    run_session(
        ProtocolVersion::new(2, 3),
        None,
        Box::new(move |p, _vm| {
            p.get_volume_metadata(expected_row).is_some_and(|m| {
                m.scan_complete && m.journal_id == Some(2002) && m.resume_usn == 950
            })
        }),
        Box::new(|server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let start_scan = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                start_scan.header.message_type,
                MessageType::StartVolumeScan.to_u16(),
                "restart after interrupted journal replacement must scan, not open journal"
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanAttemptStarted.to_u16(),
                &ScanAttemptStartedPayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let full_batch = encode_scan_batch_v2(
                VolumeId(1),
                &[
                    make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                    make_mft_v2(10, 5, "Work", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                    make_mft_v2(11, 10, "base.txt", 100, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
                    make_mft_v2(20, 10, "chunk1_a.txt", 11, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
                    make_mft_v2(21, 10, "chunk1_b.txt", 22, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
                    make_mft_v2(22, 10, "chunk2_c.txt", 33, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
                ],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanRecordBatchV2.to_u16(),
                &full_batch,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::ScanComplete.to_u16(),
                &ScanCompletePayload {
                    volume_id: VolumeId(1),
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let open = read_svc_frame(&server_pipe, &shutdown, deadline);
            assert_eq!(
                open.header.message_type,
                MessageType::OpenUsnJournal.to_u16()
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::UsnJournalOpened.to_u16(),
                &UsnJournalOpenedPayload {
                    volume_id: VolumeId(1),
                    journal_id: JournalId(2002),
                    current_usn: 950,
                }
                .to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            let delta = encode_journal_batch_v3(
                VolumeId(1),
                950,
                &[
                    make_usn_v3(
                        23,
                        10,
                        910,
                        K_USN_REASON_FILE_DELETE,
                        "write_fail_replay.txt",
                        0,
                        0,
                    ),
                    make_usn_v3(
                        24,
                        10,
                        920,
                        K_USN_REASON_FILE_CREATE,
                        "post_replace.txt",
                        55,
                        4096,
                    ),
                ],
            );
            assert!(PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::JournalRecordBatchV3.to_u16(),
                &delta,
                Some(shutdown.as_ref()),
                Some(deadline),
            ));
            drain_service_pipe_until_close(&server_pipe, &shutdown);
        }),
    );

    // Compare final restarted DB state against a clean scan!
    let verify_pipe = IndexPipeline::new();
    assert!(verify_pipe.open(&db_utf8, None));
    verify_pipe.rebuild_all(|_| {});
    let restarted_resp = verify_pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 99,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 64,
            query: to_u16(".txt"),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    let mut restarted_names: Vec<String> = restarted_resp
        .candidates
        .iter()
        .map(|c| String::from_utf16_lossy(&c.name))
        .collect();
    restarted_names.sort();
    assert_eq!(
        restarted_names,
        vec![
            "base.txt",
            "chunk1_a.txt",
            "chunk1_b.txt",
            "chunk2_c.txt",
            "post_replace.txt",
        ]
    );
    verify_pipe.close();
}

// ---------------------------------------------------------------------------
// D1 & D2 Regression: Authoritative shallow+deep indexed refresh, volume disable,
// and watch enumeration failures (normal & overflow) without stale rows.
// ---------------------------------------------------------------------------

/// A folder the user keeps out of the index is not in it, but still exists: its parent is listed
/// from disk, and the size of the parent says it is not complete.
#[test]
fn a_folder_kept_out_of_the_index_is_still_listed() {
    use ff_engine::volume_identity::resolve_volume_key_for_drive_letter;
    use ff_protocol::settings::{DirectoryRule, VolumeSetting};

    let tmp = TempDir::new().expect("tempdir");
    let shown = fs::canonicalize(tmp.path()).expect("canonical path");
    let shown = shown
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned();
    for folder in ["Private", "Open"] {
        fs::create_dir(tmp.path().join(folder)).expect("folder");
        fs::write(tmp.path().join(folder).join("a.txt"), b"abc").expect("file");
    }
    let drive = shown.chars().next().expect("drive letter");
    let key = resolve_volume_key_for_drive_letter(drive as u16).expect("volume key");

    let pipeline = Arc::new(IndexPipeline::new());
    let db = tmp.path().join("index.db");
    assert!(pipeline.open(&db.to_string_lossy(), None));
    let volume = pipeline.resolve_volume(&key);
    assert!(pipeline.set_volume_available(volume, true, 1));
    let private = format!(r"{shown}\Private");
    pipeline.set_volume_rules(
        volume,
        VolumeSetting {
            key: format!("{drive}:\\"),
            enabled: true,
            rules: vec![DirectoryRule {
                path: private.clone(),
                include: false,
            }],
        },
    );

    const DIR: u32 = 0x10;
    let mut records = vec![make_mft_v2(5, 5, &format!("{drive}:"), 0, 0, DIR)];
    let mut parent = 5;
    for (id, name) in (100..).zip(shown.split('\\').skip(1)) {
        records.push(make_mft_v2(id, parent, name, 0, 0, DIR));
        parent = id;
    }
    records.extend([
        make_mft_v2(200, parent, "Private", 0, 0, DIR),
        make_mft_v2(201, 200, "a.txt", 3, 8, 0x20),
        make_mft_v2(210, parent, "Open", 0, 0, DIR),
        make_mft_v2(211, 210, "a.txt", 3, 8, 0x20),
    ]);
    assert!(pipeline.apply_mft_batch_v2(volume, &records));

    let complete = |id: u64| {
        pipeline
            .get_folder_aggregate(volume, ff_indexstore::identity::FileId::from_ntfs(id))
            .expect("folder size")
            .complete
    };
    assert!(!complete(parent), "part of the folder is not indexed");
    assert!(!complete(5));
    assert!(complete(210));

    let token = unique_token("excluded");
    let session = current_session_id();
    let publisher = Arc::new(SnapshotPublisher::new());
    let prefix = format!(r"Local\FastFiles.Excluded.{token}");
    assert!(publisher.start(session, Some(&prefix)));
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::new(PrivilegedConnection::new()),
        Arc::clone(&pipeline),
    ));
    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&publisher),
        Arc::new(DirectoryWatcher::new()),
        Arc::clone(&vm),
        Arc::new(BackgroundVolumeCrawler::new(
            Arc::clone(&pipeline),
            Arc::clone(&vm),
        )),
    ));
    server.assume_index_current_for_testing();
    let pipe_name = format!(r"\\.\pipe\FastFiles.Excluded.{token}");
    assert!(server.start(session, Some(&pipe_name)));
    server.publish_snapshot();

    let deadline = Instant::now() + Duration::from_secs(10);
    let client = connect_pipe_client(&pipe_name);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let frame = read_ui_frame_timeout(&client, Duration::from_secs(3)).expect("SubscribeAck");
    let ack = SubscribeAckPayload::decode(&frame.payload).expect("decode SubscribeAck");
    let section = String::from_utf16_lossy(&ack.section_name);
    let names_in = |path: &str| -> Option<Vec<String>> {
        let generation = publisher.current_generation();
        let name = format!("{section}.{generation}");
        let snapshot = read_mapped_snapshot_section(&name, generation)?;
        let path = to_u16(path);
        let (_, dir) = snapshot
            .iter()
            .find(|(p, _)| windows_path_equal_u16(p, &path))?;
        Some(
            dir.entries
                .iter()
                .map(|e| String::from_utf16_lossy(&e.name))
                .collect(),
        )
    };

    // The root is offered unasked. It must not lack what the rules keep out of the index.
    let root = names_in(&format!("{drive}:\\")).expect("root listing");
    assert!(root.len() > 1, "not listed from disk: {root:?}");

    for (path, expected) in [(&shown, "Private"), (&private, "a.txt")] {
        let request = RequestDirectoryPayload { path: to_u16(path) };
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            UiMessageType::RequestDirectory.to_u16(),
            &request.encode().unwrap(),
            None,
            Some(deadline),
        ));
        let listed = || names_in(path).is_some_and(|names| names.iter().any(|n| n == expected));
        while !listed() {
            assert!(Instant::now() < deadline, "{path}: {:?}", names_in(path));
            thread::sleep(Duration::from_millis(15));
        }
        // Later publications must not take the listing from the index either.
        server.publish_snapshot();
        assert!(listed());
    }
    server.stop();
    publisher.stop();
}

#[test]
fn d1_d2_indexed_shallow_deep_refresh_disable_and_watch_overflow_failures() {
    use ff_engine::volume_identity::resolve_volume_key_for_drive_letter;
    use ff_protocol::records::{K_USN_FIELD_MASK_ALL, UsnDeltaFixedV2, UsnDeltaV2};
    use ff_protocol::settings::VolumeSetting;

    let tmp = TempDir::new().expect("tempdir");
    let db_dir = tmp.path().join("db");
    let watch_dir = tmp.path().join("watch_d2");
    fs::create_dir_all(&db_dir).expect("db_dir");
    fs::create_dir_all(&watch_dir).expect("watch_dir");
    fs::write(watch_dir.join("alive.txt"), b"alive").expect("write alive.txt");

    // Pick the real drive letter of our temp directory so `resolve_drive_letter_cached`
    // resolves the volume key deterministically without mocking Win32 drive APIs.
    let tmp_str = tmp.path().to_string_lossy().into_owned();
    let drive_char = tmp_str
        .chars()
        .next()
        .filter(|c| c.is_ascii_alphabetic())
        .unwrap_or('C')
        .to_ascii_uppercase();
    let drive_u16 = drive_char as u16;
    let vol_key = resolve_volume_key_for_drive_letter(drive_u16)
        .expect("resolve real volume key for temp drive");

    let db_utf8 = db_dir.join("d1_d2.db").to_string_lossy().into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));
    let vol_id = pipeline.resolve_volume(&vol_key);
    assert!(pipeline.set_volume_available(vol_id, true, 1));
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: format!("{drive_char}:\\"),
            enabled: true,
            rules: Vec::new(),
        },
    );

    const DIR_ATTR: u32 = 0x10;
    const FILE_ATTR: u32 = 0x20;
    const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
    const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;

    // Seed: root + 140 shallow siblings (so our depth-5 directory falls outside the
    // shallow pre-warm budget) + `D1Shallow` + `ZZZ_D1A\D1B\D1C\D1D\D1Deep`.
    let mut initial_records = vec![make_mft_v2(5, 5, &format!("{drive_char}:"), 0, 0, DIR_ATTR)];
    for i in 0..140u64 {
        initial_records.push(make_mft_v2(
            1000 + i,
            5,
            &format!("AAA_Pad_{i:03}"),
            0,
            0,
            DIR_ATTR,
        ));
    }
    initial_records.extend([
        make_mft_v2(2000, 5, "D1Shallow", 0, 0, DIR_ATTR),
        make_mft_v2(2001, 2000, "shallow_old.txt", 11, 4096, FILE_ATTR),
        make_mft_v2(2002, 2000, "shallow_del.txt", 12, 4096, FILE_ATTR),
        make_mft_v2(3001, 5, "ZZZ_D1A", 0, 0, DIR_ATTR),
        make_mft_v2(3002, 3001, "D1B", 0, 0, DIR_ATTR),
        make_mft_v2(3003, 3002, "D1C", 0, 0, DIR_ATTR),
        make_mft_v2(3004, 3003, "D1D", 0, 0, DIR_ATTR),
        make_mft_v2(3005, 3004, "D1Deep", 0, 0, DIR_ATTR),
        make_mft_v2(3006, 3005, "deep_old.txt", 21, 4096, FILE_ATTR),
        make_mft_v2(3007, 3005, "deep_del.txt", 22, 4096, FILE_ATTR),
    ]);
    assert!(pipeline.apply_mft_batch_v2(vol_id, &initial_records));

    let sid = current_session_id();
    let tok = unique_token("d1_d2");
    let pipe_name = format!(r"\\.\pipe\FastFiles.D1D2.{tok}");
    let snap_prefix = format!(r"Local\FastFiles.D1D2Snap.{tok}");

    let snapshot_publisher = Arc::new(SnapshotPublisher::new());
    assert!(snapshot_publisher.start(sid, Some(&snap_prefix)));
    let watcher = Arc::new(DirectoryWatcher::new());
    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));
    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&snapshot_publisher),
        Arc::clone(&watcher),
        Arc::clone(&vm),
        Arc::clone(&crawler),
    ));
    server.assume_index_current_for_testing();
    assert!(server.start(sid, Some(&pipe_name)));
    server.publish_snapshot();

    let client = connect_pipe_client(&pipe_name);
    let deadline = Instant::now() + Duration::from_secs(10);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let ack_frame = read_ui_frame_timeout(&client, Duration::from_secs(3)).expect("SubscribeAck");
    assert_eq!(
        ack_frame.header.message_type,
        UiMessageType::SubscribeAck.to_u16()
    );
    let ack = SubscribeAckPayload::decode(&ack_frame.payload).expect("decode SubscribeAck");
    let base_prefix = String::from_utf16_lossy(&ack.section_name);

    let shallow_path = to_u16(&format!(r"{drive_char}:\D1Shallow"));
    let deep_path = to_u16(&format!(r"{drive_char}:\ZZZ_D1A\D1B\D1C\D1D\D1Deep"));

    let read_latest_snap = |pub_ref: &SnapshotPublisher, prefix: &str| {
        let g = pub_ref.current_generation();
        let sec = format!("{prefix}.{g}");
        (g, read_mapped_snapshot_section(&sec, g).expect("map snap"))
    };

    // Request both shallow and deep indexed directories so both enter the working set.
    for path in [&shallow_path, &deep_path] {
        let req = RequestDirectoryPayload { path: path.clone() };
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            UiMessageType::RequestDirectory.to_u16(),
            &req.encode().unwrap(),
            None,
            Some(deadline),
        ));
    }

    let wait_cached = Instant::now() + Duration::from_secs(5);
    let mut cached_both = false;
    while Instant::now() < wait_cached {
        let (_g, snap) = read_latest_snap(&snapshot_publisher, &base_prefix);
        let has_shallow = snap
            .iter()
            .any(|(p, d)| windows_path_equal_u16(p, &shallow_path) && d.entries.len() == 2);
        let has_deep = snap
            .iter()
            .any(|(p, d)| windows_path_equal_u16(p, &deep_path) && d.entries.len() == 2);
        if has_shallow && has_deep {
            cached_both = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        cached_both,
        "both shallow and deep indexed directories must be cached in snapshot"
    );

    // Mutate BOTH shallow and deep directories via USN commit WITHOUT re-requesting them.
    let make_usn = |usn: u64, frn: u64, parent: u64, name: &str, reason: u32, size: u64| {
        let name_u16 = to_u16(name);
        UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                usn,
                file_reference_number: frn,
                parent_file_reference_number: parent,
                reason,
                timestamp: 20,
                creation_time: 10,
                last_modified_time: 20,
                last_access_time: 20,
                size_bytes: size,
                file_attributes: FILE_ATTR,
                field_mask: K_USN_FIELD_MASK_ALL,
                file_name_length_chars: name_u16.len() as u16,
            },
            file_name: name_u16,
        }
    };
    let mutations = vec![
        make_usn(
            101,
            2001,
            2000,
            "shallow_renamed.txt",
            USN_REASON_RENAME_NEW_NAME,
            11,
        ),
        make_usn(
            102,
            2002,
            2000,
            "shallow_del.txt",
            USN_REASON_FILE_DELETE,
            0,
        ),
        make_usn(
            103,
            3006,
            3005,
            "deep_renamed.txt",
            USN_REASON_RENAME_NEW_NAME,
            21,
        ),
        make_usn(104, 3007, 3005, "deep_del.txt", USN_REASON_FILE_DELETE, 0),
    ];
    assert!(pipeline.apply_usn_batch_v2(vol_id, &mutations));
    let pre_gen = snapshot_publisher.current_generation();
    server.publish_snapshot();
    let (post_gen, snap_after) = read_latest_snap(&snapshot_publisher, &base_prefix);
    assert!(post_gen > pre_gen);

    let shallow_dir_after = snap_after
        .iter()
        .find(|(p, _)| windows_path_equal_u16(p, &shallow_path))
        .map(|(_, d)| d)
        .expect("shallow dir present after rename");
    let shallow_names: Vec<String> = shallow_dir_after
        .entries
        .iter()
        .map(|e| String::from_utf16_lossy(&e.name))
        .collect();
    assert_eq!(shallow_names, vec!["shallow_renamed.txt"]);

    let deep_dir_after = snap_after
        .iter()
        .find(|(p, _)| windows_path_equal_u16(p, &deep_path))
        .map(|(_, d)| d)
        .expect("deep dir present after rename");
    let deep_names: Vec<String> = deep_dir_after
        .entries
        .iter()
        .map(|e| String::from_utf16_lossy(&e.name))
        .collect();
    assert_eq!(deep_names, vec!["deep_renamed.txt"]);

    // Disable the volume -> stale indexed working-set entries MUST be invalidated and
    // must NOT override subsequent fallback requests or unavailable state.
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: format!("{drive_char}:\\"),
            enabled: false,
            rules: Vec::new(),
        },
    );
    server.publish_snapshot();
    let (_gen_disabled, snap_disabled) = read_latest_snap(&snapshot_publisher, &base_prefix);
    assert!(
        !snap_disabled
            .iter()
            .any(|(p, _)| windows_path_equal_u16(p, &shallow_path)
                || windows_path_equal_u16(p, &deep_path)),
        "disabled volume must invalidate cached indexed working-set entries"
    );

    // --- D2: Watch enumeration errors (normal AND overflow) must clear stale rows ---
    let watch_u16 = to_u16(&watch_dir.to_string_lossy());
    let req_watch = RequestDirectoryPayload {
        path: watch_u16.clone(),
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &req_watch.encode().unwrap(),
        None,
        Some(deadline),
    ));

    let wait_watch = Instant::now() + Duration::from_secs(5);
    let mut owner_tok = None;
    while Instant::now() < wait_watch {
        let (_g, snap) = read_latest_snap(&snapshot_publisher, &base_prefix);
        if let Some((_, d)) = snap
            .iter()
            .find(|(p, _)| windows_path_equal_u16(p, &watch_u16))
            && d.status == DirectoryEnumerationStatus::Success
            && d.entries.len() == 1
        {
            owner_tok = server.current_watch_owner_token_for_testing(&watch_u16);
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let owner_tok = owner_tok.expect("watch_dir must be cached with owner token");

    // 1) Normal watch notification fails with AccessDenied -> empty entries + AccessDenied status.
    server.set_directory_enumerator_fault_injector_for_testing(Some(Arc::new(|_| {
        Some(DirectoryEnumerationStatus::AccessDenied)
    })));
    server.simulate_watch_callback_for_testing(&watch_u16, owner_tok, false);
    let (_g1, snap_denied) = read_latest_snap(&snapshot_publisher, &base_prefix);
    let denied_dir = snap_denied
        .iter()
        .find(|(p, _)| windows_path_equal_u16(p, &watch_u16))
        .map(|(_, d)| d)
        .expect("watch_dir entry present on AccessDenied");
    assert_eq!(denied_dir.status, DirectoryEnumerationStatus::AccessDenied);
    assert!(
        denied_dir.entries.is_empty(),
        "AccessDenied watch failure must clear stale actionable entries"
    );

    // 2) Recovery restores live rows.
    server.set_directory_enumerator_fault_injector_for_testing(None);
    server.simulate_watch_callback_for_testing(&watch_u16, owner_tok, false);
    let (_g2, snap_recovered) = read_latest_snap(&snapshot_publisher, &base_prefix);
    let rec_dir = snap_recovered
        .iter()
        .find(|(p, _)| windows_path_equal_u16(p, &watch_u16))
        .map(|(_, d)| d)
        .expect("watch_dir recovered");
    assert_eq!(rec_dir.status, DirectoryEnumerationStatus::Success);
    assert_eq!(rec_dir.entries.len(), 1);
    assert_eq!(rec_dir.entries[0].name, to_u16("alive.txt"));

    // 3) Overflow rescan fails with NotFound -> MUST NOT skip update; clears stale rows!
    server.set_directory_enumerator_fault_injector_for_testing(Some(Arc::new(|_| {
        Some(DirectoryEnumerationStatus::NotFound)
    })));
    server.simulate_watch_callback_for_testing(&watch_u16, owner_tok, true);
    let (_g3, snap_overflow_fail) = read_latest_snap(&snapshot_publisher, &base_prefix);
    let ov_dir = snap_overflow_fail
        .iter()
        .find(|(p, _)| windows_path_equal_u16(p, &watch_u16))
        .map(|(_, d)| d)
        .expect("watch_dir entry present on overflow NotFound");
    assert_eq!(ov_dir.status, DirectoryEnumerationStatus::NotFound);
    assert!(
        ov_dir.entries.is_empty(),
        "overflow watch failure must clear stale actionable entries"
    );

    // 4) Clear fault, add second file, simulate refresh -> restores both current rows.
    server.set_directory_enumerator_fault_injector_for_testing(None);
    fs::write(watch_dir.join("restored.txt"), b"ok").expect("write restored.txt");
    server.simulate_watch_callback_for_testing(&watch_u16, owner_tok, true);
    let (_g4, snap_restored) = read_latest_snap(&snapshot_publisher, &base_prefix);
    let rest_dir = snap_restored
        .iter()
        .find(|(p, _)| windows_path_equal_u16(p, &watch_u16))
        .map(|(_, d)| d)
        .expect("watch_dir restored");
    assert_eq!(rest_dir.status, DirectoryEnumerationStatus::Success);
    let rest_names: Vec<String> = rest_dir
        .entries
        .iter()
        .map(|e| String::from_utf16_lossy(&e.name))
        .collect();
    assert_eq!(rest_names, vec!["alive.txt", "restored.txt"]);

    drop(client);
    server.stop();
    snapshot_publisher.stop();
    pipeline.close();
}

#[test]
fn b3_b4_late_enum_failure_second_chunk_rollback_restart_and_fencing() {
    use ff_protocol::records::{K_USN_FIELD_MASK_ALL, UsnDeltaFixedV2, UsnDeltaV2};

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("b3_b4_r5.db");
    let db_utf8 = db_path.to_string_lossy().into_owned();
    let key = VolumeKey::new([0xB4; 16], 0x7777_8888);
    let vol_setting = VolumeSetting {
        key: r"C:\".to_owned(),
        enabled: true,
        rules: Vec::new(),
    };

    let mut initial = Vec::with_capacity(6_520);
    initial.push(make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY));
    initial.push(make_mft_v2(10, 5, "Dir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY));
    for i in 0..6_500u64 {
        initial.push(make_mft_v2(
            1_000 + i,
            10,
            &format!("file_{i:05}.txt"),
            100,
            4096,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }

    let pipe = Arc::new(IndexPipeline::new());
    assert!(pipe.open(&db_utf8, None));
    pipe.set_reconciliation_seen_budget_bytes(4096);
    let vol_id = pipe.resolve_volume(&key);
    assert!(pipe.set_volume_available(vol_id, true, 1));
    pipe.set_volume_rules(vol_id, vol_setting.clone());
    assert!(pipe.apply_mft_batch_v2(vol_id, &initial));
    assert!(pipe.mark_scan_complete(vol_id));
    assert!(pipe.set_last_reconciliation_time(vol_id, 999));

    // 1. Late enumeration failure on page 1 (after page 0 succeeded) MUST NOT delete any rows!
    pipe.begin_reconciliation_pass(vol_id);
    assert!(pipe.apply_mft_batch_v2(vol_id, &initial[..12])); // keep only 12 rows
    pipe.set_volume_write_fault_injector(Some(Arc::new(|b, _| {
        b == VolumeWriteFaultBoundary::ReconciliationEnumPage { page_index: 1 }
    })));
    assert_eq!(
        pipe.finish_reconciliation_pass(vol_id),
        ReconciliationPassOutcome::EnumerationFailed
    );
    assert!(!pipe.is_reconciliation_pass_active(vol_id));
    assert_eq!(
        pipe.get_volume_metadata(vol_id).unwrap().entry_count,
        initial.len() as u64,
        "late enumeration failure must authorize zero pruning"
    );
    pipe.set_volume_write_fault_injector(None);

    // 2. Concurrent mutation while removal chunk 1 is staged: entry re-upserted during pause
    //    between chunk 0 and chunk 1 MUST NOT be deleted by stale chunk 1.
    pipe.begin_reconciliation_pass(vol_id);
    assert!(pipe.apply_mft_batch_v2(vol_id, &initial[..12])); // FRNs 1010..7499 staged for removal
    // FRN 6500 (`file_05500.txt`) is in chunk 1 (index >= 5000). Re-upsert it after chunk 0!
    let revive_pipe = Arc::clone(&pipe);
    pipe.set_reconciliation_chunk_committed_hook(Some(Arc::new(move |vid, chunk_idx, _| {
        if chunk_idx == 0 {
            let name = to_u16("file_05500_revived.txt");
            assert!(revive_pipe.apply_usn_batch_v2(
                vid,
                &[UsnDeltaV2 {
                    fixed: UsnDeltaFixedV2 {
                        usn: 55,
                        file_reference_number: 6_500,
                        parent_file_reference_number: 10,
                        reason: 0x100,
                        field_mask: K_USN_FIELD_MASK_ALL,
                        size_bytes: 999,
                        file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                        file_name_length_chars: name.len() as u16,
                        ..Default::default()
                    },
                    file_name: name,
                }],
            ));
        }
    })));
    // Also inject second-chunk rollback on chunk 1 AFTER the revive? First test config fence,
    // so let chunk 1 run here to verify FRN 6500 survives chunk 1!
    assert_eq!(
        pipe.finish_reconciliation_pass(vol_id),
        ReconciliationPassOutcome::Completed
    );
    pipe.set_reconciliation_chunk_committed_hook(None);
    let diag_revive = pipe.last_reconciliation_diagnostics(vol_id).unwrap();
    assert!(diag_revive.concurrent_mutations_fenced >= 1);
    let revived_resp = pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 501,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 10,
            query: to_u16("file_05500_revived.txt"),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(
        revived_resp.candidates.len(),
        1,
        "concurrently updated entry must not be removed by staged chunk 1"
    );

    // 3. Mid-pass configuration change rejects completing obsolete pass.
    assert!(pipe.apply_mft_batch_v2(vol_id, &initial));
    pipe.begin_reconciliation_pass(vol_id);
    assert!(pipe.apply_mft_batch_v2(vol_id, &initial[..12]));
    pipe.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: vec![ff_protocol::settings::DirectoryRule {
                path: r"C:\Excluded".to_owned(),
                include: false,
            }],
        },
    );
    assert_eq!(
        pipe.finish_reconciliation_pass(vol_id),
        ReconciliationPassOutcome::Incomplete
    );
    assert_eq!(
        pipe.get_volume_metadata(vol_id).unwrap().entry_count,
        initial.len() as u64
    );
    // Restore original rules for part 4.
    pipe.set_volume_rules(vol_id, vol_setting.clone());

    // 4. Second-chunk rollback (`chunk_index: 1`) + engine restart + retry convergence.
    pipe.begin_reconciliation_pass(vol_id);
    assert!(pipe.apply_mft_batch_v2(vol_id, &initial[..12])); // 6490 removals -> 5000 + 1490
    pipe.set_volume_write_fault_injector(Some(Arc::new(|b, _| {
        b == VolumeWriteFaultBoundary::ReconciliationRemoveChunk { chunk_index: 1 }
    })));
    assert_eq!(
        pipe.finish_reconciliation_pass(vol_id),
        ReconciliationPassOutcome::RemovalFailed {
            committed_removals: 5_000
        }
    );
    assert!(!pipe.is_reconciliation_pass_active(vol_id));
    assert_eq!(
        pipe.get_volume_metadata(vol_id)
            .unwrap()
            .last_reconciliation_time,
        999
    );
    pipe.close();

    // Restart engine on the same DB: chunk-0 removals stay gone, untouched chunk-1 entries survive!
    let reopened = IndexPipeline::new();
    assert!(reopened.open(&db_utf8, None));
    let reopened_vol = reopened.resolve_volume(&key);
    reopened.set_volume_rules(reopened_vol, vol_setting);
    reopened.rebuild_all(|_| {});
    assert_eq!(
        reopened
            .get_volume_metadata(reopened_vol)
            .unwrap()
            .entry_count,
        (initial.len() - 5_000) as u64,
        "chunk 0 removals stay reflected and chunk 1 untouched entries survive across restart"
    );

    // Complete retry pass converges to the 12 kept entries.
    reopened.begin_reconciliation_pass(reopened_vol);
    assert!(reopened.apply_mft_batch_v2(reopened_vol, &initial[..12]));
    assert_eq!(
        reopened.finish_reconciliation_pass(reopened_vol),
        ReconciliationPassOutcome::Completed
    );
    assert_eq!(
        reopened
            .get_volume_metadata(reopened_vol)
            .unwrap()
            .entry_count,
        12
    );

    let leftover_tmp = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("fastfiles.recon.")
        })
        .count();
    assert_eq!(leftover_tmp, 0);
    reopened.close();
}

/// Z4 regression: when two clients request the same queued failing directory path while
/// workers are busy, BOTH clients receive the targeted `DirectoryError` instead of only
/// the last requester.
#[test]
fn z4_shared_failing_directory_delivers_error_to_all_queued_requesters() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("r5_z4.db");
    let block_dirs: Vec<Vec<u16>> = (0..4)
        .map(|i| {
            let d = tmp.path().join(format!("r5_blk_{i}"));
            fs::create_dir_all(&d).unwrap();
            to_u16(&d.to_string_lossy())
        })
        .collect();
    let fail_dir = tmp.path().join("r5_shared_fail");
    fs::create_dir_all(&fail_dir).unwrap();
    let fail_u16 = to_u16(&fail_dir.to_string_lossy());

    let sid = current_session_id();
    let tok = unique_token("r5_z4");
    let pipe_name = format!(r"\\.\pipe\FastFiles.R5Z4.{tok}");
    let snap_prefix = format!(r"Local\FastFiles.R5Z4Snap.{tok}");

    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_path.to_string_lossy(), None));
    let publisher = Arc::new(SnapshotPublisher::new());
    assert!(publisher.start(sid, Some(&snap_prefix)));
    let watcher = Arc::new(DirectoryWatcher::new());
    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));
    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&publisher),
        Arc::clone(&watcher),
        Arc::clone(&vm),
        Arc::clone(&crawler),
    ));

    let blocked = Arc::new((parking_lot::Mutex::new(0usize), parking_lot::Condvar::new()));
    let release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    struct UnblockGuard(Arc<(parking_lot::Mutex<bool>, parking_lot::Condvar)>);
    impl Drop for UnblockGuard {
        fn drop(&mut self) {
            *self.0.0.lock() = true;
            self.0.1.notify_all();
        }
    }
    let _guard = UnblockGuard(Arc::clone(&release));

    {
        let b_dirs = block_dirs.clone();
        let f_u16 = fail_u16.clone();
        let blk = Arc::clone(&blocked);
        let rel = Arc::clone(&release);
        server.set_directory_enumerator_fault_injector_for_testing(Some(Arc::new(move |path| {
            if b_dirs.iter().any(|b| windows_path_equal_u16(b, path)) {
                {
                    let mut c = blk.0.lock();
                    *c += 1;
                    blk.1.notify_all();
                }
                let mut g = rel.0.lock();
                while !*g {
                    rel.1.wait(&mut g);
                }
                return None;
            }
            if windows_path_equal_u16(&f_u16, path) {
                return Some(DirectoryEnumerationStatus::NotFound);
            }
            None
        })));
    }

    assert!(server.start(sid, Some(&pipe_name)));
    server.publish_snapshot();

    let c1 = connect_pipe_client(&pipe_name);
    let c2 = connect_pipe_client(&pipe_name);
    let dl = Instant::now() + Duration::from_secs(10);
    for c in [&c1, &c2] {
        assert!(PipeFraming::write_frame_overlapped(
            c,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(dl),
        ));
        let _ = read_ui_frame_timeout(c, Duration::from_secs(2)).expect("SubscribeAck");
    }

    for b in &block_dirs {
        assert!(PipeFraming::write_frame_overlapped(
            &c1,
            UiMessageType::RequestDirectory.to_u16(),
            &RequestDirectoryPayload { path: b.clone() }
                .encode()
                .unwrap(),
            None,
            Some(dl),
        ));
    }
    {
        let w_dl = Instant::now() + Duration::from_secs(5);
        let mut c = blocked.0.lock();
        while *c < 4 {
            assert!(!blocked.1.wait_until(&mut c, w_dl).timed_out());
        }
    }

    // Both clients queue the exact same failing path while all 4 workers are busy.
    for c in [&c1, &c2] {
        assert!(PipeFraming::write_frame_overlapped(
            c,
            UiMessageType::RequestDirectory.to_u16(),
            &RequestDirectoryPayload {
                path: fail_u16.clone(),
            }
            .encode()
            .unwrap(),
            None,
            Some(dl),
        ));
    }
    thread::sleep(Duration::from_millis(50));
    {
        *release.0.lock() = true;
        release.1.notify_all();
    }

    let mut c1_err = false;
    let mut c2_err = false;
    let err_dl = Instant::now() + Duration::from_secs(5);
    while (!c1_err || !c2_err) && Instant::now() < err_dl {
        if !c1_err
            && let Some(f) = read_ui_frame_timeout(&c1, Duration::from_millis(150))
            && f.header.message_type == UiMessageType::DirectoryError.to_u16()
            && let Some(e) = DirectoryErrorPayload::decode(&f.payload)
            && windows_path_equal_u16(&e.path, &fail_u16)
        {
            assert_eq!(e.reason, DirectoryErrorReason::NoLongerAvailable);
            c1_err = true;
        }
        if !c2_err
            && let Some(f) = read_ui_frame_timeout(&c2, Duration::from_millis(150))
            && f.header.message_type == UiMessageType::DirectoryError.to_u16()
            && let Some(e) = DirectoryErrorPayload::decode(&f.payload)
            && windows_path_equal_u16(&e.path, &fail_u16)
        {
            assert_eq!(e.reason, DirectoryErrorReason::NoLongerAvailable);
            c2_err = true;
        }
    }
    assert!(
        c1_err && c2_err,
        "R5 Z4 regression: both clients must receive DirectoryError (c1={c1_err}, c2={c2_err})"
    );

    drop(c2);
    drop(c1);
    server.stop();
    publisher.stop();
    pipeline.close();
}

/// A service that drops every connection right away, as it does with a second signed-in user's
/// engine, must not be hammered: each attempt also interrupts the engine's own crawl.
#[test]
fn p4_refused_engine_connects_less_and_less_often() {
    let tmp = TempDir::new().expect("tempdir");
    let pipe_name = format!(r"\\.\pipe\FastFiles.P4.{}", unique_token("refused"));
    let sd = build_current_user_pipe_security_descriptor().expect("pipe SD");
    let sa = sd.as_security_attributes();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&pipe_name, Some(&sa), 4, move |server_pipe, shutdown| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let _ = read_svc_frame(&server_pipe, &shutdown, deadline);
            let ack = HandshakeAckPayload {
                negotiated_version: ProtocolVersion { major: 2, minor: 3 },
            };
            let _ = PipeFraming::write_frame_overlapped(
                &server_pipe,
                MessageType::HandshakeAck.to_u16(),
                &ack.to_le_bytes(),
                Some(shutdown.as_ref()),
                Some(deadline),
            );
            counted.fetch_add(1, Ordering::AcqRel);
            // SAFETY: `server_pipe` is an open server pipe handle owned by this worker.
            unsafe {
                let _ = FlushFileBuffers(server_pipe.as_raw());
                let _ = DisconnectNamedPipe(server_pipe.as_raw());
            }
        })
        .expect("start mock service pipe");

    let conn = PrivilegedConnection::new();
    conn.set_control_pipe_name_for_testing(pipe_name);
    conn.set_service_identity_verifier_for_testing(Arc::new(|_| true));
    conn.start(tmp.path().to_path_buf(), Arc::new(|_, _| {}));
    thread::sleep(Duration::from_secs(5));
    conn.stop();
    listener.stop();
    // At once, then after about 1 and 2 more seconds.
    let count = connections.load(Ordering::Acquire);
    assert!((2..=4).contains(&count), "{count} connections in 5 s");
}
