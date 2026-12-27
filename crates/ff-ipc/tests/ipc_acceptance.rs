//! Black-box acceptance and regression tests for `ff-ipc`.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ff_ipc::{
    EventGuard, FrameReadStatus, OwnedHandle, PipeListener, PipeListenerError, read_frame,
    read_frame_detailed, read_frame_overlapped, read_frame_overlapped_detailed,
    read_frame_overlapped_detailed_with_validator, write_frame, write_frame_empty,
    write_frame_overlapped,
};
use ff_protocol::frame::{
    FRAME_HEADER_SIZE, FrameHeader, FrameValidation, K_CURRENT_STRUCT_VERSION, K_MAX_FRAME_SIZE,
    validate_frame,
};
use windows_sys::Win32::Foundation::{
    ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    WriteFile,
};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};

static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_pipe_name(tag: &str) -> String {
    let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        r"\\.\pipe\FastFiles.IpcAcceptance.{tag}.{}.{seq}",
        std::process::id()
    )
}

fn encode_wide_nul(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = OsStr::new(s).encode_wide().collect();
    wide.push(0);
    wide
}

fn connect_client(pipe_name: &str, overlapped: bool) -> OwnedHandle {
    let wide = encode_wide_nul(pipe_name);
    let flags = FILE_ATTRIBUTE_NORMAL | if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        // SAFETY: `wide` is NUL-terminated UTF-16 and arguments follow Win32 `CreateFileW`.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        };
        // SAFETY: `CreateFileW` returned a newly opened handle or `INVALID_HANDLE_VALUE`.
        if let Some(handle) = unsafe { OwnedHandle::from_raw(raw) } {
            return handle;
        }
        assert!(
            Instant::now() < deadline,
            "timed out connecting to test pipe {pipe_name}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn write_raw_overlapped(pipe: &OwnedHandle, bytes: &[u8]) {
    let ev = EventGuard::new_manual_reset(false).expect("create event");
    // SAFETY: All-zeroes is valid initial state for Win32 `OVERLAPPED`.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = ev.as_raw();
    let mut written: u32 = 0;
    // SAFETY: `pipe` is a valid overlapped handle, `bytes` outlives the I/O wait,
    // and `ov` stays pinned until `GetOverlappedResult` completes.
    let ok = unsafe {
        WriteFile(
            pipe.as_raw(),
            bytes.as_ptr(),
            bytes.len() as u32,
            &raw mut written,
            &raw mut ov,
        )
    };
    if ok == 0 {
        let mut transferred: u32 = 0;
        // SAFETY: `pipe` and `ov` are valid and `bwait = 1` waits synchronously for completion.
        let gor =
            unsafe { GetOverlappedResult(pipe.as_raw(), &raw const ov, &raw mut transferred, 1) };
        assert_ne!(gor, 0, "GetOverlappedResult failed for raw pipe write");
        assert_eq!(transferred as usize, bytes.len());
    } else {
        assert_eq!(written as usize, bytes.len());
    }
}

fn create_sync_server_pipe(pipe_name: &str) -> OwnedHandle {
    let wide = encode_wide_nul(pipe_name);
    // SAFETY: `wide` is NUL-terminated UTF-16 and arguments match `CreateNamedPipeW`.
    let raw = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            64 * 1024,
            64 * 1024,
            0,
            ptr::null(),
        )
    };
    // SAFETY: `CreateNamedPipeW` returned a newly created handle or `INVALID_HANDLE_VALUE`.
    unsafe { OwnedHandle::from_raw(raw) }.expect("CreateNamedPipeW failed")
}

#[test]
fn sync_named_pipe_round_trip() {
    let name = unique_pipe_name("sync_rt");
    let server = create_sync_server_pipe(&name);
    let client_name = name.clone();

    let client_thread = thread::spawn(move || {
        let client = connect_client(&client_name, false);
        assert!(write_frame(&client, 12, &[10, 20, 30, 40]));
        assert!(write_frame_empty(&client, 13));
    });

    // SAFETY: `server` is a valid synchronous server pipe handle.
    let connected = unsafe { ConnectNamedPipe(server.as_raw(), ptr::null_mut()) };
    if connected == 0 {
        // SAFETY: `GetLastError` reads calling thread's last-error slot.
        let err = unsafe { GetLastError() };
        assert_eq!(err, ERROR_PIPE_CONNECTED);
    }

    let f1 = read_frame(&server).expect("first sync frame");
    assert_eq!(f1.header.message_type, 12);
    assert_eq!(f1.payload, vec![10, 20, 30, 40]);

    let (status, f2) = read_frame_detailed(&server);
    assert_eq!(status, FrameReadStatus::Ok);
    let f2 = f2.expect("second sync frame");
    assert_eq!(f2.header.message_type, 13);
    assert!(f2.payload.is_empty());

    client_thread.join().expect("client thread");
}

#[test]
fn overlapped_round_trip_and_pre_allocation_frame_rejection() {
    let name = unique_pipe_name("ov_rt");
    let rejected_statuses = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let rejected_cb = Arc::clone(&rejected_statuses);

    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&name, None, 4, move |pipe, shutdown| {
            let deadline = Some(Instant::now() + Duration::from_secs(5));
            loop {
                let (status, frame) = read_frame_overlapped_detailed_with_validator(
                    &pipe,
                    Some(&shutdown),
                    deadline,
                    validate_frame,
                );
                if status == FrameReadStatus::Ok {
                    let frame = frame.expect("Ok must return frame");
                    let _ = write_frame_overlapped(
                        &pipe,
                        frame.header.message_type,
                        &frame.payload,
                        Some(&shutdown),
                        deadline,
                    );
                } else {
                    rejected_cb.lock().push(status);
                    break;
                }
            }
        })
        .expect("listener start");

    // 1) Valid echo round-trip
    {
        let client = connect_client(&name, true);
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        assert!(write_frame_overlapped(
            &client,
            12,
            &[0xDE, 0xAD, 0xBE, 0xEF],
            None,
            deadline
        ));
        let reply = read_frame_overlapped(&client, None, deadline).expect("echo reply");
        assert_eq!(reply.header.message_type, 12);
        assert_eq!(reply.payload, vec![0xDE, 0xAD, 0xBE, 0xEF]);
    }

    // 2) u32::MAX frame length rejected pre-allocation without OOM/panic
    {
        let client = connect_client(&name, true);
        let bad_hdr = FrameHeader::new(u32::MAX, K_CURRENT_STRUCT_VERSION, 12).to_le_bytes();
        write_raw_overlapped(&client, &bad_hdr);
        let (status, frame) = read_frame_overlapped_detailed(
            &client,
            None,
            Some(Instant::now() + Duration::from_secs(2)),
        );
        assert_ne!(status, FrameReadStatus::Ok);
        assert!(frame.is_none());
    }

    // 3) K_MAX_FRAME_SIZE + 1 rejected pre-allocation
    {
        let client = connect_client(&name, true);
        let bad_hdr =
            FrameHeader::new(K_MAX_FRAME_SIZE + 1, K_CURRENT_STRUCT_VERSION, 12).to_le_bytes();
        write_raw_overlapped(&client, &bad_hdr);
        let (status, _) = read_frame_overlapped_detailed(
            &client,
            None,
            Some(Instant::now() + Duration::from_secs(2)),
        );
        assert_ne!(status, FrameReadStatus::Ok);
    }

    // 4) Gap MessageType 11 rejected pre-allocation
    {
        let client = connect_client(&name, true);
        let bad_hdr =
            FrameHeader::new(FRAME_HEADER_SIZE as u32, K_CURRENT_STRUCT_VERSION, 11).to_le_bytes();
        write_raw_overlapped(&client, &bad_hdr);
        let (status, _) = read_frame_overlapped_detailed(
            &client,
            None,
            Some(Instant::now() + Duration::from_secs(2)),
        );
        assert_ne!(status, FrameReadStatus::Ok);
    }

    // 5) Bad struct version rejected
    {
        let client = connect_client(&name, true);
        let bad_hdr = FrameHeader::new(FRAME_HEADER_SIZE as u32, 99, 12).to_le_bytes();
        write_raw_overlapped(&client, &bad_hdr);
        let (status, _) = read_frame_overlapped_detailed(
            &client,
            None,
            Some(Instant::now() + Duration::from_secs(2)),
        );
        assert_ne!(status, FrameReadStatus::Ok);
    }

    listener.stop();

    let statuses = rejected_statuses.lock();
    assert!(statuses.contains(&FrameReadStatus::InvalidFrame(
        FrameValidation::RejectedOversizedFrame
    )));
    assert!(statuses.contains(&FrameReadStatus::InvalidFrame(
        FrameValidation::RejectedUnknownMessageType
    )));
    assert!(statuses.contains(&FrameReadStatus::InvalidFrame(
        FrameValidation::RejectedUnsupportedStructVersion
    )));
}

#[test]
fn first_pipe_instance_squat_fails_and_rejects_remote_clients() {
    let name = unique_pipe_name("squat");
    let listener1 = PipeListener::new();
    listener1
        .start(&name, None, |_pipe| {})
        .expect("first listener must start");

    assert_ne!(
        listener1.last_create_mode() & PIPE_REJECT_REMOTE_CLIENTS,
        0,
        "PIPE_REJECT_REMOTE_CLIENTS must be enforced"
    );

    let squatter = PipeListener::new();
    let err = squatter
        .start(&name, None, |_pipe| {})
        .expect_err("squatter must fail loudly due to FILE_FLAG_FIRST_PIPE_INSTANCE");
    assert!(matches!(err, PipeListenerError::FirstInstanceFailed { .. }));

    listener1.stop();
}

#[test]
fn stop_wakes_blocked_overlapped_readers_and_joins() {
    let name = unique_pipe_name("stop_wake");
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let (status_tx, status_rx) = std::sync::mpsc::channel();

    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&name, None, 4, move |pipe, shutdown| {
            let _ = accepted_tx.send(());
            let (status, _) = read_frame_overlapped_detailed(&pipe, Some(&shutdown), None);
            let _ = status_tx.send(status);
        })
        .expect("listener start");

    let _client = connect_client(&name, true);
    accepted_rx.recv().expect("server accepted client");

    let start = Instant::now();
    listener.stop();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "stop() must cancel blocked reader promptly"
    );
    assert_eq!(
        status_rx.recv().expect("reader status"),
        FrameReadStatus::Cancelled
    );
}

#[test]
fn panic_isolation_and_concurrent_connection_cap() {
    let name = unique_pipe_name("panic_iso");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);

    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&name, None, 4, move |pipe, shutdown| {
            let idx = calls_cb.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                panic!("simulated worker panic");
            }
            let deadline = Some(Instant::now() + Duration::from_secs(5));
            if let Some(frame) = read_frame_overlapped(&pipe, Some(&shutdown), deadline) {
                let _ = write_frame_overlapped(
                    &pipe,
                    frame.header.message_type,
                    &frame.payload,
                    Some(&shutdown),
                    deadline,
                );
            }
        })
        .expect("listener start");

    {
        let c1 = connect_client(&name, true);
        let deadline = Some(Instant::now() + Duration::from_secs(2));
        let _ = write_frame_overlapped(&c1, 12, b"boom", None, deadline);
        assert!(read_frame_overlapped(&c1, None, deadline).is_none());
    }
    {
        let c2 = connect_client(&name, true);
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        assert!(write_frame_overlapped(&c2, 12, b"alive", None, deadline));
        let reply = read_frame_overlapped(&c2, None, deadline).expect("second client succeeds");
        assert_eq!(reply.payload, b"alive");
    }

    listener.stop();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn idle_timeout_vs_post_header_timeout_disconnect() {
    let name = unique_pipe_name("post_hdr_timeout");
    let (hdr_tx, hdr_rx) = std::sync::mpsc::channel();
    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&name, None, 2, move |pipe, shutdown| {
            // Send 8-byte header promising 64-byte payload, then stall.
            let hdr = FrameHeader::new(
                (FRAME_HEADER_SIZE + 64) as u32,
                K_CURRENT_STRUCT_VERSION,
                12,
            )
            .to_le_bytes();
            write_raw_overlapped(&pipe, &hdr);
            let _ = hdr_tx.send(());
            let _ = shutdown.wait(5000);
        })
        .expect("listener start");

    let client = connect_client(&name, true);
    hdr_rx.recv().expect("header sent");
    let (status, frame) = read_frame_overlapped_detailed(
        &client,
        None,
        Some(Instant::now() + Duration::from_millis(60)),
    );
    assert_eq!(status, FrameReadStatus::Disconnected);
    assert!(frame.is_none());
    listener.stop();
}

#[cfg(feature = "ipc-testing")]
#[test]
fn partial_frame_disconnect_and_bounded_quarantine_cap() {
    use ff_ipc::pipe_framing::testing;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;

    static QUARANTINE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _guard = QUARANTINE_LOCK.lock();
    testing::reset_testing_hooks();

    // 1) Partial-header write fault -> Disconnected
    let name = unique_pipe_name("partial_disc");
    let ready = Arc::new(EventGuard::new_manual_reset(false).expect("ready event"));
    let ready_cb = Arc::clone(&ready);
    let (status_tx, status_rx) = std::sync::mpsc::channel();

    let listener = PipeListener::new();
    listener
        .start_with_shutdown(&name, None, 2, move |pipe, shutdown| {
            assert_eq!(ready_cb.wait(2000), WAIT_OBJECT_0);
            let (status, _) = read_frame_overlapped_detailed(
                &pipe,
                Some(&shutdown),
                Some(Instant::now() + Duration::from_millis(60)),
            );
            let _ = status_tx.send(status);
        })
        .expect("listener start");

    let client = connect_client(&name, true);
    testing::fail_next_overlapped_frame_write_after_bytes(4);
    assert!(!write_frame_overlapped(
        &client,
        12,
        &[1, 2, 3, 4],
        None,
        Some(Instant::now() + Duration::from_secs(2))
    ));
    ready.set().expect("signal ready");
    assert_eq!(
        status_rx.recv().expect("reader status"),
        FrameReadStatus::Disconnected
    );
    drop(client);
    listener.stop();

    // 2) Bounded quarantine cap (32) and reaping
    let _ = testing::reap_quarantined_operations();
    let mut listeners = Vec::new();
    let mut clients = Vec::new();
    for idx in 0..34 {
        let qname = unique_pipe_name(&format!("qcap_{idx}"));
        let qlistener = PipeListener::new();
        qlistener
            .start_with_shutdown(&qname, None, 1, |_pipe, shutdown| {
                let _ = shutdown.wait(5000);
            })
            .expect("qlistener start");
        let qclient = connect_client(&qname, true);
        testing::force_next_overlapped_cancel_to_quarantine(true);
        let (qstatus, _) = read_frame_overlapped_detailed(
            &qclient,
            None,
            Some(Instant::now() + Duration::from_millis(5)),
        );
        assert_eq!(qstatus, FrameReadStatus::Disconnected);
        listeners.push(qlistener);
        clients.push(qclient);
    }
    assert_eq!(testing::quarantined_operation_count(), 32);

    drop(clients);
    for l in listeners {
        l.stop();
    }
    let _ = testing::reap_quarantined_operations();
    assert_eq!(testing::quarantined_operation_count(), 0);
    testing::reset_testing_hooks();
}
