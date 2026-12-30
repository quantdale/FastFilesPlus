//! Black-box acceptance and regression tests for `ff-indexsvc`.
//!
//! Covers `ConnectionRegistry` connection-scoped `VolumeId`/`JournalId` isolation,
//! `CommandSurface` closed allowlist & wall-clock revalidation, `ScanAttemptBarrier`,
//! and `ScanWorkerBoundary` panic/error handling (`catch_unwind` never emitting
//! `ScanComplete`).

use std::io::Read;
use std::os::windows::io::{AsHandle, IntoRawHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ff_indexsvc::command_surface::{is_allowed_client_request, should_revalidate};
use ff_indexsvc::connection_registry::ConnectionRegistry;
use ff_indexsvc::journal_worker_boundary::{JournalWorkerSignal, run_journal_worker_boundary};
use ff_indexsvc::scan_attempt_barrier::{ScanAttemptBarrierDecision, apply_scan_attempt_barrier};
use ff_indexsvc::scan_worker_boundary::{ScanWorkerExceptionKind, run_scan_worker_boundary};
use ff_indexsvc::service_connection::{decode_start_volume_scan_for_version, refuse_volume_scan};
use ff_indexsvc::service_worker_lifecycle::{ActiveWorker, reap_finished_workers};
use ff_indexsvc::usn_journal_reader::JournalStreamOutcome;
use ff_indexsvc::volume_scanner::ScanRunResult;
use ff_protocol::commands::{
    JournalResumeInvalidPayload, MessageType, StartVolumeScanRequest, VolumeId,
};
use ff_protocol::frame::FRAME_HEADER_SIZE;
use ff_protocol::version::ProtocolVersion;
use parking_lot::Mutex;
use std::sync::Arc;
use tempfile::NamedTempFile;

#[test]
fn connection_registry_enforces_connection_scoped_volume_and_journal_isolation() {
    let registry = ConnectionRegistry::new();
    let v1 = VolumeId(1);
    let v2 = VolumeId(2);

    // Connection 101 acquires scan and USN journal on v1.
    assert!(registry.try_mark_volume_scan_started(101, v1));
    assert!(registry.try_mark_usn_journal_opened(101, v1));

    // Same connection may idempotently restart its own scan or journal.
    assert!(registry.try_mark_volume_scan_started(101, v1));
    assert!(registry.try_mark_usn_journal_opened(101, v1));

    // Cross-connection hijack, stop, or close MUST be rejected.
    assert!(!registry.try_mark_volume_scan_started(202, v1));
    assert!(!registry.try_stop_volume_scan(202, v1));
    assert!(!registry.try_mark_usn_journal_opened(202, v1));
    assert!(!registry.try_close_usn_journal(202, v1));

    // Connection 202 can own v2 independently.
    assert!(registry.try_mark_volume_scan_started(202, v2));
    assert!(registry.try_mark_usn_journal_opened(202, v2));

    // Teardown of 101 frees v1 without disturbing 202's ownership of v2.
    registry.teardown_connection(101);
    assert!(registry.try_mark_volume_scan_started(202, v1));
    assert!(registry.try_mark_usn_journal_opened(202, v1));
    assert!(registry.try_stop_volume_scan(202, v2));
    assert!(!registry.try_stop_volume_scan(202, v2)); // already stopped
    assert!(registry.try_close_usn_journal(202, v2));
    assert!(!registry.try_close_usn_journal(202, v2));
}

#[test]
fn command_surface_closed_allowlist_and_revalidation_interval() {
    let mut allowed = Vec::new();
    for raw in 0u16..=64 {
        if is_allowed_client_request(raw) {
            allowed.push(raw);
        }
    }
    assert_eq!(
        allowed,
        vec![
            MessageType::EnumerateVolumes as u16,
            MessageType::StartVolumeScan as u16,
            MessageType::StopVolumeScan as u16,
            MessageType::OpenUsnJournal as u16,
            MessageType::CloseUsnJournal as u16,
            MessageType::Heartbeat as u16,
        ]
    );

    // Handshake, gap 11, reply-only frames, and arbitrary integers are rejected.
    assert!(!is_allowed_client_request(MessageType::Handshake as u16));
    assert!(!is_allowed_client_request(MessageType::HandshakeAck as u16));
    assert!(!is_allowed_client_request(11));
    assert!(!is_allowed_client_request(
        MessageType::ScanRecordBatch as u16
    ));
    assert!(!is_allowed_client_request(MessageType::ScanComplete as u16));
    assert!(!is_allowed_client_request(MessageType::ScanFailed as u16));
    assert!(!is_allowed_client_request(
        MessageType::ScanAttemptStarted as u16
    ));
    assert!(!is_allowed_client_request(u16::MAX));

    let t0 = Instant::now();
    let interval = Duration::from_secs(20);
    assert!(!should_revalidate(t0, t0, interval));
    assert!(!should_revalidate(
        t0 + Duration::from_millis(19_999),
        t0,
        interval
    ));
    assert!(should_revalidate(t0 + interval, t0, interval));
}

#[test]
fn scan_attempt_barrier_capability_gate_and_write_failure() {
    let mut called = false;
    let legacy = apply_scan_attempt_barrier(false, || {
        called = true;
        false
    });
    assert!(!called);
    assert_eq!(legacy, ScanAttemptBarrierDecision::Proceed);

    assert_eq!(
        apply_scan_attempt_barrier(true, || true),
        ScanAttemptBarrierDecision::Proceed
    );
    assert_eq!(
        apply_scan_attempt_barrier(true, || false),
        ScanAttemptBarrierDecision::TearDown
    );
}

#[test]
fn scan_worker_boundary_catches_panic_and_aborts_without_emitting_scan_complete() {
    let tmp = NamedTempFile::new().expect("temp file");
    let handle = tmp.as_file().as_handle();

    // 1. Panic inside worker is caught, sets transport_failed, invokes on_panic, never writes ScanComplete.
    let transport_failed = AtomicBool::new(false);
    let abort_called = AtomicBool::new(false);
    let panic_called = AtomicBool::new(false);

    run_scan_worker_boundary(
        handle,
        &transport_failed,
        || -> ScanRunResult {
            panic!("simulated worker fault");
        },
        |_| {
            abort_called.store(true, Ordering::Relaxed);
        },
        |kind| {
            assert_eq!(kind, ScanWorkerExceptionKind::Panic);
            panic_called.store(true, Ordering::Relaxed);
        },
    );
    assert!(transport_failed.load(Ordering::Relaxed));
    assert!(panic_called.load(Ordering::Relaxed));
    assert!(!abort_called.load(Ordering::Relaxed));
    assert_eq!(tmp.as_file().metadata().expect("metadata").len(), 0);

    // 2. FailureAbortedConnection / TransportFailed triggers connection abort.
    for abort_outcome in [
        ScanRunResult::TransportFailed,
        ScanRunResult::FailureAbortedConnection,
    ] {
        let tf = AtomicBool::new(false);
        let aborted = AtomicBool::new(false);
        let panicked = AtomicBool::new(false);
        run_scan_worker_boundary(
            handle,
            &tf,
            || abort_outcome,
            |outcome| {
                assert_eq!(outcome, abort_outcome);
                aborted.store(true, Ordering::Relaxed);
            },
            |_| panicked.store(true, Ordering::Relaxed),
        );
        assert!(tf.load(Ordering::Relaxed));
        assert!(aborted.load(Ordering::Relaxed));
        assert!(!panicked.load(Ordering::Relaxed));
    }

    // 3. Completed / FailedTerminalDelivered / Cancelled leave transport_failed false.
    for ok_outcome in [
        ScanRunResult::Completed,
        ScanRunResult::FailedTerminalDelivered,
        ScanRunResult::Cancelled,
    ] {
        let tf = AtomicBool::new(false);
        let aborted = AtomicBool::new(false);
        run_scan_worker_boundary(
            handle,
            &tf,
            || ok_outcome,
            |_| aborted.store(true, Ordering::Relaxed),
            |_| panic!("unexpected panic callback"),
        );
        assert!(!tf.load(Ordering::Relaxed));
        assert!(!aborted.load(Ordering::Relaxed));
    }
}

#[test]
fn start_volume_scan_rejects_v1_payload_on_v2_3_connection() {
    let req = StartVolumeScanRequest {
        volume_id: VolumeId(7),
        flags: 0,
        resume_cursor: vec![0xAA, 0xBB],
    };
    let v1_payload = req.encode_v1().expect("encode v1");
    let v2_payload = req.encode().expect("encode v2");
    assert_eq!(v1_payload.len(), 6 + 2);
    assert_eq!(v2_payload.len(), 8 + 2);

    let v2_3 = ProtocolVersion::new(2, 3);
    let v1_0 = ProtocolVersion::new(1, 0);

    // On a {2, 3} connection, legacy 6-byte V1 payload (including empty cursor 6B and 2B cursor 8B)
    // must be rejected.
    let empty_v1 = StartVolumeScanRequest {
        volume_id: VolumeId(7),
        flags: 0,
        resume_cursor: Vec::new(),
    }
    .encode_v1()
    .expect("encode empty v1");
    assert_eq!(empty_v1.len(), 6);
    assert!(decode_start_volume_scan_for_version(&empty_v1, v2_3).is_none());
    assert!(decode_start_volume_scan_for_version(&v1_payload, v2_3).is_none());

    // Valid V2 payload succeeds on {2, 3}.
    assert_eq!(
        decode_start_volume_scan_for_version(&v2_payload, v2_3),
        Some(req.clone())
    );

    // On a {1, 0} connection, V1 succeeds and V2 is rejected.
    assert_eq!(
        decode_start_volume_scan_for_version(&v1_payload, v1_0),
        Some(req)
    );
    assert!(decode_start_volume_scan_for_version(&v2_payload, v1_0).is_none());
}

#[test]
fn j1_journal_worker_boundary_releases_ownership_reaps_dead_workers_and_signals_loss() {
    let registry = Arc::new(ConnectionRegistry::new());
    let write_mutex = Mutex::new(());
    let v1_id = VolumeId(11);
    let v2_ver = ProtocolVersion::new(3, 0);
    let v1_ver = ProtocolVersion::new(1, 0);

    // 1. On v2+, setup/read/parse/resume-invalid failures release registry lease and send
    //    per-volume `JournalResumeInvalid` without aborting the connection (`transport_failed == false`).
    for outcome in [
        JournalStreamOutcome::SetupFailed,
        JournalStreamOutcome::ReadFailed,
        JournalStreamOutcome::ParseFailed,
        JournalStreamOutcome::ResumePositionInvalid,
    ] {
        let tmp = NamedTempFile::new().expect("tmp");
        let lease = registry
            .try_acquire_usn_journal_lease(100, v1_id)
            .expect("acquire lease");
        assert_eq!(registry.usn_journal_owner(v1_id), Some(100));

        let stop = AtomicBool::new(false);
        let tf = AtomicBool::new(false);
        let sig = run_journal_worker_boundary(
            tmp.as_file().as_handle(),
            &write_mutex,
            &registry,
            100,
            v1_id,
            lease,
            v2_ver,
            &stop,
            &tf,
            || outcome,
            |_| {},
        );
        assert_eq!(sig, JournalWorkerSignal::NotifiedResumeInvalid(outcome));
        assert!(!tf.load(Ordering::Acquire));
        assert_eq!(
            registry.usn_journal_owner(v1_id),
            None,
            "lease must be released immediately on unexpected journal exit ({outcome:?})"
        );

        let bytes = std::fs::read(tmp.path()).expect("read pipe file");
        assert_eq!(
            bytes.len(),
            FRAME_HEADER_SIZE + JournalResumeInvalidPayload::WIRE_SIZE
        );
        let hdr = ff_protocol::frame::FrameHeader::from_le_bytes(
            bytes[..FRAME_HEADER_SIZE].try_into().unwrap(),
        );
        assert_eq!(hdr.message_type, MessageType::JournalResumeInvalid.to_u16());
        let decoded =
            JournalResumeInvalidPayload::decode(&bytes[FRAME_HEADER_SIZE..]).expect("payload");
        assert_eq!(decoded.volume_id, v1_id);
    }

    // 2. Worker panic on v2+ catches unwind, releases lease, and notifies peer.
    {
        let tmp = NamedTempFile::new().expect("tmp");
        let lease = registry
            .try_acquire_usn_journal_lease(100, v1_id)
            .expect("acquire lease");
        let stop = AtomicBool::new(false);
        let tf = AtomicBool::new(false);
        let sig = run_journal_worker_boundary(
            tmp.as_file().as_handle(),
            &write_mutex,
            &registry,
            100,
            v1_id,
            lease,
            v2_ver,
            &stop,
            &tf,
            || -> JournalStreamOutcome { panic!("simulated journal reader panic") },
            |_| {},
        );
        assert_eq!(
            sig,
            JournalWorkerSignal::Panicked {
                notified_peer: true
            }
        );
        assert!(!tf.load(Ordering::Acquire));
        assert_eq!(registry.usn_journal_owner(v1_id), None);
        assert_eq!(
            std::fs::read(tmp.path()).unwrap().len(),
            FRAME_HEADER_SIZE + JournalResumeInvalidPayload::WIRE_SIZE
        );
    }

    // 3. On legacy v1 (which lacks JournalResumeInvalid), unexpected failure or panic aborts
    //    the connection via `transport_failed = true` and releases the lease so engine reconnects.
    {
        let tmp = NamedTempFile::new().expect("tmp");
        let lease = registry
            .try_acquire_usn_journal_lease(200, v1_id)
            .expect("acquire lease");
        let stop = AtomicBool::new(false);
        let tf = AtomicBool::new(false);
        let sig = run_journal_worker_boundary(
            tmp.as_file().as_handle(),
            &write_mutex,
            &registry,
            200,
            v1_id,
            lease,
            v1_ver,
            &stop,
            &tf,
            || JournalStreamOutcome::ReadFailed,
            |_| {},
        );
        assert_eq!(
            sig,
            JournalWorkerSignal::AbortedConnection(JournalStreamOutcome::ReadFailed)
        );
        assert!(tf.load(Ordering::Acquire));
        assert_eq!(registry.usn_journal_owner(v1_id), None);
        assert_eq!(std::fs::read(tmp.path()).unwrap().len(), 0);
    }

    // 4. Intentional cancellation emits no loss frame, leaves transport_failed false, and releases lease.
    {
        let tmp = NamedTempFile::new().expect("tmp");
        let lease = registry
            .try_acquire_usn_journal_lease(300, v1_id)
            .expect("acquire lease");
        let stop = AtomicBool::new(true);
        let tf = AtomicBool::new(false);
        let sig = run_journal_worker_boundary(
            tmp.as_file().as_handle(),
            &write_mutex,
            &registry,
            300,
            v1_id,
            lease,
            v2_ver,
            &stop,
            &tf,
            || JournalStreamOutcome::Cancelled,
            |_| {},
        );
        assert_eq!(sig, JournalWorkerSignal::Cancelled);
        assert!(!tf.load(Ordering::Acquire));
        assert_eq!(registry.usn_journal_owner(v1_id), None);
        assert_eq!(std::fs::read(tmp.path()).unwrap().len(), 0);
    }

    // 5. `reap_finished_workers` removes and joins completed journal threads.
    let mut workers = vec![ActiveWorker {
        volume_id: v1_id.0,
        stop_flag: Arc::new(AtomicBool::new(false)),
        thread: Some(std::thread::spawn(|| {})),
    }];
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut reaped = Vec::new();
    while reaped.is_empty() && Instant::now() < deadline {
        reaped = reap_finished_workers(&mut workers);
        if reaped.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(reaped, vec![v1_id.0]);
    assert!(workers.is_empty());
}

#[test]
fn e4_scan_of_a_volume_in_use_is_answered_and_keeps_the_connection() {
    let volume = VolumeId(4);
    let refuse = |version| {
        let (mut reader, writer) = std::io::pipe().expect("pipe");
        // SAFETY: `into_raw_handle` gives up the only owner of a valid pipe handle.
        let pipe =
            unsafe { ff_ipc::handle::OwnedHandle::from_raw(writer.into_raw_handle()) }.unwrap();
        let failed = AtomicBool::new(false);
        let answered = refuse_volume_scan(&pipe, &Mutex::new(()), volume, version, &failed);
        assert!(!failed.load(Ordering::Acquire));
        drop(pipe);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).expect("read frames");
        let mut types = Vec::new();
        while !bytes.is_empty() {
            let header = ff_protocol::frame::FrameHeader::from_le_bytes(
                bytes[..FRAME_HEADER_SIZE].try_into().unwrap(),
            );
            types.push(header.message_type);
            bytes.drain(..header.total_length as usize);
        }
        (answered, types)
    };
    let started = MessageType::ScanAttemptStarted.to_u16();
    let failed = MessageType::ScanFailed.to_u16();
    assert_eq!(
        refuse(ProtocolVersion::new(2, 3)),
        (true, vec![started, failed])
    );
    assert_eq!(refuse(ProtocolVersion::new(2, 2)), (true, vec![failed]));
    // An older engine cannot be told, so its connection still has to end.
    assert_eq!(refuse(ProtocolVersion::new(1, 0)), (false, Vec::new()));
}
