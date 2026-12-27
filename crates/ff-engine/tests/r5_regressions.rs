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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::thread;
use std::time::{Duration, Instant};

use ff_engine::background_crawler::BackgroundVolumeCrawler;
use ff_engine::directory_watcher::DirectoryWatcher;
use ff_engine::index_pipeline::{IndexPipeline, SecondaryPruningBoundary};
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
    CloseUsnJournalRequest, HandshakeAckPayload, HandshakeRequest, JournalId, MessageType,
    OpenUsnJournalRequest, ScanAttemptStartedPayload, ScanCompletePayload, ScanFailedPayload,
    ScanRecordBatchV2Header, StartVolumeScanRequest, UsnJournalOpenedPayload, VolumeId, VolumeInfo,
    VolumeList,
};
use ff_protocol::frame::validate_frame;
use ff_protocol::records::{MftRecordFixedV2, MftRecordV2};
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
    assert_eq!(meta.resume_usn, 5000);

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
