//! Full lifecycle of one `FastFiles.Svc.Ctrl` named-pipe connection.

use std::os::windows::io::AsHandle;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ff_ipc::handle::{EventGuard, OwnedHandle};
use ff_ipc::pipe_framing::{FrameReadStatus, ReceivedFrame, read_frame_overlapped_detailed};
use ff_protocol::commands::{
    CloseUsnJournalRequest, HandshakeAckPayload, HandshakeRejectPayload, HandshakeRejectReason,
    HandshakeRequest, IncompatibleVersionPayload, MessageType, OpenUsnJournalRequest,
    ScanAttemptStartedPayload, StartVolumeScanRequest, StartVolumeScanRequestV1,
    StopVolumeScanRequest, VolumeId, VolumeList, are_start_volume_scan_flags_valid,
    is_scan_cursor_length_valid,
};
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::version::{
    K_CURRENT_PROTOCOL_VERSION, ProtocolVersion, is_version_compatible,
    supports_scan_attempt_started,
};
use parking_lot::Mutex;

use crate::client_authentication::{ClientIdentity, revalidate_client, verify_client_at_handshake};
use crate::command_surface::{is_allowed_client_request, should_revalidate};
use crate::connection_registry::{ConnectionId, ConnectionRegistry};
use crate::diagnostics_hardening::write_service_lifecycle_log;
use crate::journal_worker_boundary::{JournalWorkerSignal, run_journal_worker_boundary};
use crate::scan_attempt_barrier::{ScanAttemptBarrierDecision, apply_scan_attempt_barrier};
use crate::scan_worker_boundary::run_scan_worker_boundary;
use crate::service_worker_lifecycle::{
    ActiveWorker, reap_finished_workers, stop_and_join, stop_and_join_all,
};
use crate::staleness_monitor::check_staleness_now;
use crate::usn_journal_reader::run_usn_journal_stream;
use crate::volume_enumeration::{enumerate_fixed_ntfs_volumes, resolve_volume_id_to_drive_letter};
use crate::volume_scanner::{
    ScanRunResult, ScanTerminalOutcome, run_volume_scan, send_scan_terminal,
};
use crate::write_deadline::{write_empty_frame_with_deadline, write_frame_with_deadline};

const K_INBOUND_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const K_REVALIDATION_INTERVAL: Duration = Duration::from_secs(20);
const K_REVALIDATION_FRESH_EPSILON: Duration = Duration::from_millis(100);
const K_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

fn append_boundary_diagnostic(code: DiagnosticCode, volume_id: String, state: &str) {
    let event = DiagnosticEvent::new(
        DiagnosticCategory::IndexingError,
        code,
        "",
        volume_id,
        state,
        0,
        0,
    );
    let _ = append_diagnostic(&event, DiagnosticFormat::Text);
}

fn send_incompatible_version(pipe: &OwnedHandle) -> bool {
    let payload = IncompatibleVersionPayload {
        server_version: K_CURRENT_PROTOCOL_VERSION,
    }
    .to_le_bytes();
    write_frame_with_deadline(
        pipe.as_handle(),
        MessageType::IncompatibleVersion.to_u16(),
        &payload,
        None,
    )
}

fn send_handshake_reject(pipe: &OwnedHandle, reason: HandshakeRejectReason) -> bool {
    let payload = HandshakeRejectPayload { reason }.to_le_bytes();
    write_frame_with_deadline(
        pipe.as_handle(),
        MessageType::HandshakeReject.to_u16(),
        &payload,
        None,
    )
}

fn send_volume_list(pipe: &OwnedHandle, transport_failed: &AtomicBool) -> bool {
    let list = VolumeList {
        volumes: enumerate_fixed_ntfs_volumes(),
    };
    let Some(payload) = list.encode() else {
        return false;
    };
    write_frame_with_deadline(
        pipe.as_handle(),
        MessageType::VolumeList.to_u16(),
        &payload,
        Some(transport_failed),
    )
}

fn send_scan_attempt_started(
    pipe: &OwnedHandle,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    transport_failed: &AtomicBool,
) -> bool {
    let payload = ScanAttemptStartedPayload { volume_id }.to_le_bytes();
    let _guard = write_mutex.lock();
    write_frame_with_deadline(
        pipe.as_handle(),
        MessageType::ScanAttemptStarted.to_u16(),
        &payload,
        Some(transport_failed),
    )
}

/// Tells the client that its scan of `volume_id` cannot run now because another connection is
/// scanning that volume; the client tries again later. Returns `false` if the connection must end.
pub fn refuse_volume_scan(
    pipe: &OwnedHandle,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    negotiated_version: ProtocolVersion,
    transport_failed: &AtomicBool,
) -> bool {
    // A client that knows the barrier ignores results that arrive before it.
    apply_scan_attempt_barrier(supports_scan_attempt_started(negotiated_version), || {
        send_scan_attempt_started(pipe, write_mutex, volume_id, transport_failed)
    }) == ScanAttemptBarrierDecision::Proceed
        && send_scan_terminal(
            pipe.as_handle(),
            write_mutex,
            volume_id,
            negotiated_version,
            false,
            Some(transport_failed),
        ) == ScanTerminalOutcome::FailureTerminalDelivered
}

fn perform_handshake(
    pipe: &OwnedHandle,
    shutdown_event: Option<&EventGuard>,
    install_dir: &Path,
) -> Option<(ClientIdentity, ProtocolVersion)> {
    let deadline = Instant::now() + K_HANDSHAKE_TIMEOUT;
    let (status, frame_opt) = read_frame_overlapped_detailed(pipe, shutdown_event, Some(deadline));
    if status != FrameReadStatus::Ok {
        return None;
    }
    let frame: ReceivedFrame = frame_opt?;
    if frame.header.message_type != MessageType::Handshake.to_u16() {
        return None;
    }
    let req = HandshakeRequest::decode(&frame.payload)?;

    if !is_version_compatible(K_CURRENT_PROTOCOL_VERSION, req.client_version) {
        let _ = send_incompatible_version(pipe);
        return None;
    }

    check_staleness_now();

    let identity = match verify_client_at_handshake(pipe.as_handle(), install_dir) {
        Ok(id) => id,
        Err(reason) => {
            let _ = send_handshake_reject(pipe, reason);
            return None;
        }
    };

    let negotiated_version = if req.client_version.major == K_CURRENT_PROTOCOL_VERSION.major {
        ProtocolVersion::new(
            K_CURRENT_PROTOCOL_VERSION.major,
            req.client_version
                .minor
                .min(K_CURRENT_PROTOCOL_VERSION.minor),
        )
    } else {
        req.client_version
    };

    let ack = HandshakeAckPayload { negotiated_version }.to_le_bytes();
    if !write_frame_with_deadline(
        pipe.as_handle(),
        MessageType::HandshakeAck.to_u16(),
        &ack,
        None,
    ) {
        return None;
    }

    Some((identity, negotiated_version))
}

/// Decodes a `StartVolumeScan` frame payload strictly according to `negotiated_version`
/// (`ServiceConnection.cpp:259-277` parity):
/// - `major == 1` requires the 6-byte V1 header + `resume_cursor` (`payload.len() == 6 + cursor.len()`)
/// - `major != 1` (e.g. `{2, 3}`) requires the 8-byte V2 header + `resume_cursor` (`payload.len() == 8 + cursor.len()`)
#[must_use]
pub fn decode_start_volume_scan_for_version(
    payload: &[u8],
    negotiated_version: ProtocolVersion,
) -> Option<StartVolumeScanRequest> {
    if negotiated_version.major == 1 {
        let fixed_bytes: [u8; StartVolumeScanRequestV1::WIRE_SIZE] = payload
            .get(..StartVolumeScanRequestV1::WIRE_SIZE)?
            .try_into()
            .ok()?;
        let v1 = StartVolumeScanRequestV1::from_le_bytes(fixed_bytes);
        let cursor_len = usize::from(v1.resume_cursor_len);
        if !is_scan_cursor_length_valid(v1.resume_cursor_len)
            || payload.len() != StartVolumeScanRequestV1::WIRE_SIZE + cursor_len
        {
            return None;
        }
        return Some(StartVolumeScanRequest {
            volume_id: v1.volume_id,
            flags: 0,
            resume_cursor: payload[StartVolumeScanRequestV1::WIRE_SIZE..].to_vec(),
        });
    }

    if payload.len() < StartVolumeScanRequest::FIXED_WIRE_SIZE {
        return None;
    }
    let volume_id = VolumeId(u32::from_le_bytes(payload[0..4].try_into().ok()?));
    let cursor_len_u16 = u16::from_le_bytes(payload[4..6].try_into().ok()?);
    let flags = u16::from_le_bytes(payload[6..8].try_into().ok()?);
    let cursor_len = usize::from(cursor_len_u16);
    if !is_scan_cursor_length_valid(cursor_len_u16)
        || !are_start_volume_scan_flags_valid(flags)
        || payload.len() != StartVolumeScanRequest::FIXED_WIRE_SIZE + cursor_len
    {
        return None;
    }
    Some(StartVolumeScanRequest {
        volume_id,
        flags,
        resume_cursor: payload[StartVolumeScanRequest::FIXED_WIRE_SIZE..].to_vec(),
    })
}

/// Runs one `FastFiles.Svc.Ctrl` connection until disconnect, timeout, auth
/// failure, or listener shutdown. Takes ownership of `pipe` and cleans up all
/// owned scans, journals, and registry entries before closing `pipe`.
pub fn run_ctrl_connection(
    pipe: OwnedHandle,
    shutdown_event: Option<&EventGuard>,
    install_dir: &Path,
    registry: &Arc<ConnectionRegistry>,
) {
    let pipe = Arc::new(pipe);
    let connection_id: ConnectionId = (pipe.as_raw() as usize) as u64;

    let Some((identity, negotiated_version)) =
        perform_handshake(&pipe, shutdown_event, install_dir)
    else {
        return;
    };

    let write_mutex = Arc::new(Mutex::new(()));
    let mut active_scans: Vec<ActiveWorker> = Vec::new();
    let mut active_journals: Vec<ActiveWorker> = Vec::new();
    let transport_failed = Arc::new(AtomicBool::new(false));

    let loop_result = catch_unwind(AssertUnwindSafe(|| {
        let mut disconnect = false;
        let mut idle_deadline = Instant::now() + K_INBOUND_IDLE_TIMEOUT;
        let mut last_revalidated = Instant::now();

        while !disconnect && !transport_failed.load(Ordering::Acquire) {
            let _ = reap_finished_workers(&mut active_scans);
            let _ = reap_finished_workers(&mut active_journals);
            let next_revalidate_at = last_revalidated + K_REVALIDATION_INTERVAL;
            let wake_deadline = idle_deadline.min(next_revalidate_at);

            let (read_status, frame_opt) =
                read_frame_overlapped_detailed(&*pipe, shutdown_event, Some(wake_deadline));
            if transport_failed.load(Ordering::Acquire) {
                break;
            }
            if read_status == FrameReadStatus::Timeout {
                let now = Instant::now();
                if now >= idle_deadline {
                    break;
                }
                if !revalidate_client(&identity, install_dir) {
                    break;
                }
                last_revalidated = Instant::now();
                continue;
            }
            if read_status != FrameReadStatus::Ok {
                break;
            }
            let Some(frame) = frame_opt else {
                break;
            };

            idle_deadline = Instant::now() + K_INBOUND_IDLE_TIMEOUT;

            if !is_allowed_client_request(frame.header.message_type) {
                break;
            }

            if should_revalidate(Instant::now(), last_revalidated, K_REVALIDATION_INTERVAL) {
                if !revalidate_client(&identity, install_dir) {
                    break;
                }
                last_revalidated = Instant::now();
            }

            let Some(msg_type) = MessageType::from_u16(frame.header.message_type) else {
                break;
            };

            match msg_type {
                MessageType::EnumerateVolumes => {
                    let _guard = write_mutex.lock();
                    if transport_failed.load(Ordering::Acquire) {
                        break;
                    }
                    disconnect = !send_volume_list(&pipe, &transport_failed);
                }

                MessageType::StartVolumeScan => {
                    let Some(request) =
                        decode_start_volume_scan_for_version(&frame.payload, negotiated_version)
                    else {
                        break;
                    };
                    let Some(drive_letter) = resolve_volume_id_to_drive_letter(request.volume_id)
                    else {
                        break;
                    };
                    let Some(lease_token) =
                        registry.try_acquire_volume_scan_lease(connection_id, request.volume_id)
                    else {
                        if refuse_volume_scan(
                            &pipe,
                            &write_mutex,
                            request.volume_id,
                            negotiated_version,
                            &transport_failed,
                        ) {
                            continue;
                        }
                        break;
                    };
                    stop_and_join(&mut active_scans, request.volume_id.0);

                    if apply_scan_attempt_barrier(
                        supports_scan_attempt_started(negotiated_version),
                        || {
                            send_scan_attempt_started(
                                &pipe,
                                &write_mutex,
                                request.volume_id,
                                &transport_failed,
                            )
                        },
                    ) == ScanAttemptBarrierDecision::TearDown
                    {
                        break;
                    }

                    let stop_flag = Arc::new(AtomicBool::new(false));
                    let worker_stop = Arc::clone(&stop_flag);
                    let worker_pipe = Arc::clone(&pipe);
                    let worker_mutex = Arc::clone(&write_mutex);
                    let worker_transport = Arc::clone(&transport_failed);
                    let worker_registry = Arc::clone(registry);
                    let volume_id = request.volume_id;
                    let resume_cursor = request.resume_cursor;
                    let low_priority = (request.flags
                        & ff_protocol::commands::K_START_VOLUME_SCAN_LOW_PRIORITY)
                        != 0;

                    match thread::Builder::new()
                        .name(format!("ff-scan-{}", volume_id.0))
                        .spawn(move || {
                            run_scan_worker_boundary(
                                worker_pipe.as_handle(),
                                &worker_transport,
                                || {
                                    run_volume_scan(
                                        worker_pipe.as_handle(),
                                        &worker_mutex,
                                        volume_id,
                                        drive_letter,
                                        &resume_cursor,
                                        low_priority,
                                        negotiated_version,
                                        &worker_stop,
                                        Some(&worker_transport),
                                    )
                                },
                                |outcome| {
                                    let unreportable =
                                        outcome == ScanRunResult::FailureAbortedConnection;
                                    if unreportable {
                                        append_boundary_diagnostic(
                                            DiagnosticCode::ScanFailed,
                                            volume_id.0.to_string(),
                                            "scan-failure-not-representable-connection-abort",
                                        );
                                    }
                                    write_service_lifecycle_log(if unreportable {
                                        "scan worker failure unreportable to negotiated peer: connection abort requested; no terminal appended"
                                    } else {
                                        "scan worker transport failure: connection abort requested; no terminal appended"
                                    });
                                },
                                |_kind| {
                                    append_boundary_diagnostic(
                                        DiagnosticCode::ScanFailed,
                                        volume_id.0.to_string(),
                                        "scan-worker-panic",
                                    );
                                    write_service_lifecycle_log(
                                        "scan worker panic boundary: connection abort requested; no terminal appended",
                                    );
                                },
                            );
                            let _ = worker_registry.release_volume_scan_lease(
                                connection_id,
                                volume_id,
                                lease_token,
                            );
                        }) {
                        Ok(handle) => {
                            active_scans.push(ActiveWorker {
                                volume_id: volume_id.0,
                                stop_flag,
                                thread: Some(handle),
                            });
                        }
                        Err(_) => {
                            break;
                        }
                    }
                }

                MessageType::StopVolumeScan => {
                    let Some(request) = StopVolumeScanRequest::decode(&frame.payload) else {
                        break;
                    };
                    if registry.is_volume_scan_owned_by_other(connection_id, request.volume_id) {
                        break;
                    }
                    // The scan may have ended, and given the volume up, while the request was sent.
                    stop_and_join(&mut active_scans, request.volume_id.0);
                    let _ = registry.try_stop_volume_scan(connection_id, request.volume_id);
                }

                MessageType::OpenUsnJournal => {
                    let Some(request) = OpenUsnJournalRequest::decode(&frame.payload) else {
                        break;
                    };
                    let Some(drive_letter) = resolve_volume_id_to_drive_letter(request.volume_id)
                    else {
                        break;
                    };
                    let _ = reap_finished_workers(&mut active_journals);
                    stop_and_join(&mut active_journals, request.volume_id.0);
                    let Some(lease_token) =
                        registry.try_acquire_usn_journal_lease(connection_id, request.volume_id)
                    else {
                        break;
                    };

                    let stop_flag = Arc::new(AtomicBool::new(false));
                    let worker_stop = Arc::clone(&stop_flag);
                    let worker_pipe = Arc::clone(&pipe);
                    let worker_mutex = Arc::clone(&write_mutex);
                    let worker_transport = Arc::clone(&transport_failed);
                    let worker_registry = Arc::clone(registry);
                    let volume_id = request.volume_id;
                    let resume_usn = request.resume_usn;

                    match thread::Builder::new()
                        .name(format!("ff-usn-{}", volume_id.0))
                        .spawn(move || {
                            run_journal_worker_boundary(
                                worker_pipe.as_handle(),
                                &worker_mutex,
                                &worker_registry,
                                connection_id,
                                volume_id,
                                lease_token,
                                negotiated_version,
                                &worker_stop,
                                &worker_transport,
                                || {
                                    run_usn_journal_stream(
                                        worker_pipe.as_handle(),
                                        &worker_mutex,
                                        volume_id,
                                        drive_letter,
                                        resume_usn,
                                        negotiated_version,
                                        &worker_stop,
                                        Some(&worker_transport),
                                    )
                                },
                                |signal| match signal {
                                    JournalWorkerSignal::Cancelled => {}
                                    JournalWorkerSignal::NotifiedResumeInvalid(outcome) => {
                                        if outcome
                                            != crate::usn_journal_reader::JournalStreamOutcome::ResumePositionInvalid
                                        {
                                            append_boundary_diagnostic(
                                                DiagnosticCode::Unknown,
                                                volume_id.0.to_string(),
                                                "journal-worker-unexpected-exit",
                                            );
                                            write_service_lifecycle_log(
                                                "journal worker ended unexpectedly: notified engine to recover",
                                            );
                                        }
                                    }
                                    JournalWorkerSignal::AbortedConnection(_) => {
                                        append_boundary_diagnostic(
                                            DiagnosticCode::Unknown,
                                            volume_id.0.to_string(),
                                            "journal-worker-connection-abort",
                                        );
                                        write_service_lifecycle_log(
                                            "journal worker failure: connection abort requested for recovery",
                                        );
                                    }
                                    JournalWorkerSignal::Panicked { .. } => {
                                        append_boundary_diagnostic(
                                            DiagnosticCode::Unknown,
                                            volume_id.0.to_string(),
                                            "journal-worker-panic",
                                        );
                                        write_service_lifecycle_log(
                                            "journal worker panic boundary: lease released and recovery signaled",
                                        );
                                    }
                                },
                            );
                        }) {
                        Ok(handle) => {
                            active_journals.push(ActiveWorker {
                                volume_id: volume_id.0,
                                stop_flag,
                                thread: Some(handle),
                            });
                        }
                        Err(_) => {
                            let _ = registry.release_usn_journal_lease(
                                connection_id,
                                request.volume_id,
                                lease_token,
                            );
                            break;
                        }
                    }
                }

                MessageType::CloseUsnJournal => {
                    let Some(request) = CloseUsnJournalRequest::decode(&frame.payload) else {
                        break;
                    };
                    let _ = reap_finished_workers(&mut active_journals);
                    if registry.is_usn_journal_owned_by_other(connection_id, request.volume_id) {
                        break;
                    }
                    stop_and_join(&mut active_journals, request.volume_id.0);
                    let _ = registry.try_close_usn_journal(connection_id, request.volume_id);
                }

                MessageType::Heartbeat => {
                    if should_revalidate(
                        Instant::now(),
                        last_revalidated,
                        K_REVALIDATION_FRESH_EPSILON,
                    ) {
                        if !revalidate_client(&identity, install_dir) {
                            break;
                        }
                        last_revalidated = Instant::now();
                    }
                    let _guard = write_mutex.lock();
                    if transport_failed.load(Ordering::Acquire) {
                        break;
                    }
                    disconnect = !write_empty_frame_with_deadline(
                        pipe.as_handle(),
                        MessageType::HeartbeatAck.to_u16(),
                        Some(&transport_failed),
                    );
                }

                _ => {
                    break;
                }
            }
        }
    }));

    if loop_result.is_err() {
        append_boundary_diagnostic(
            DiagnosticCode::Unknown,
            String::new(),
            "ctrl-dispatch-panic",
        );
        write_service_lifecycle_log("ctrl connection panic boundary: disconnecting for teardown");
    }

    stop_and_join_all(&mut active_scans);
    stop_and_join_all(&mut active_journals);
    registry.teardown_connection(connection_id);
    drop(identity);
    drop(pipe);
}
