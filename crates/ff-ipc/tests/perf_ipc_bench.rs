//! Repeatable Phase-1 performance campaign benchmarks for `ff-ipc` overlapped pipe framing.
//!
//! Run with:
//! `cargo test --profile release-test -p ff-ipc --features ipc-testing --test perf_ipc_bench -- --ignored --nocapture`

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ff_ipc::{OwnedHandle, read_frame_overlapped, write_frame_overlapped};
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};

static BENCH_SEQ: AtomicU64 = AtomicU64::new(1);

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn wide_nul(s: &str) -> Vec<u16> {
    let mut w: Vec<u16> = OsStr::new(s).encode_wide().collect();
    w.push(0);
    w
}

fn create_overlapped_pipe_pair() -> (OwnedHandle, OwnedHandle) {
    let seq = BENCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!(r"\\.\pipe\FastFiles.PerfBench.{}.{seq}", std::process::id());
    let wide = wide_nul(&name);
    // SAFETY: `wide` is NUL-terminated UTF-16 and arguments are valid for `CreateNamedPipeW`.
    let raw_server = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            256 * 1024,
            256 * 1024,
            0,
            ptr::null(),
        )
    };
    // SAFETY: `CreateNamedPipeW` returned a newly owned handle or INVALID_HANDLE_VALUE.
    let server = unsafe { OwnedHandle::from_raw(raw_server) }.expect("create server pipe");
    let ev = ff_ipc::EventGuard::new_manual_reset(false).expect("event");
    // SAFETY: Zeroed OVERLAPPED is valid initial state.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = ev.as_raw();
    // SAFETY: `server` and `ov` are valid for `ConnectNamedPipe`.
    let conn_ok = unsafe { ConnectNamedPipe(server.as_raw(), &raw mut ov) };
    let conn_err = if conn_ok == 0 {
        // SAFETY: `GetLastError` has no preconditions.
        unsafe { GetLastError() }
    } else {
        0
    };

    // SAFETY: `wide` is NUL-terminated UTF-16.
    let raw_client = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    // SAFETY: `CreateFileW` returned a newly owned handle or INVALID_HANDLE_VALUE.
    let client = unsafe { OwnedHandle::from_raw(raw_client) }.expect("connect client");

    if conn_ok == 0 && conn_err == ERROR_IO_PENDING {
        let mut transferred = 0u32;
        // SAFETY: Wait for pending ConnectNamedPipe completion before dropping `ov`.
        let gor =
            unsafe { GetOverlappedResult(server.as_raw(), &raw const ov, &raw mut transferred, 1) };
        assert_ne!(gor, 0);
    } else if conn_ok == 0 {
        assert_eq!(conn_err, ERROR_PIPE_CONNECTED);
    }
    (server, client)
}

fn bench_frames(frame_count: usize, payload_len: usize) -> f64 {
    let mut runs = Vec::with_capacity(5);
    let payload = vec![0xA5u8; payload_len];
    for _ in 0..5 {
        let (server, client) = create_overlapped_pipe_pair();
        let writer_payload = payload.clone();
        let writer = thread::spawn(move || {
            let deadline = Some(Instant::now() + Duration::from_secs(30));
            for _ in 0..frame_count {
                assert!(write_frame_overlapped(
                    &client,
                    1,
                    &writer_payload,
                    None,
                    deadline
                ));
            }
        });
        let t = Instant::now();
        let deadline = Some(Instant::now() + Duration::from_secs(30));
        for _ in 0..frame_count {
            let frame = read_frame_overlapped(&server, None, deadline).expect("read frame");
            assert_eq!(frame.payload.len(), payload_len);
        }
        let elapsed_ms = t.elapsed().as_secs_f64() * 1000.0;
        writer.join().expect("writer join");
        runs.push(elapsed_ms);
    }
    median(&mut runs)
}

#[test]
#[ignore]
fn bench_ipc_overlapped_framing() {
    let small_frames = 5_000usize;
    let small_ms = bench_frames(small_frames, 256);
    println!(
        "BENCH_METRIC track=B name=ipc_overlapped_small_5000x256B median_ms={small_ms:.2} frames_per_sec={:.0}",
        small_frames as f64 / (small_ms / 1000.0)
    );

    let large_frames = 400usize;
    let large_len = 256 * 1024;
    let large_ms = bench_frames(large_frames, large_len);
    let total_mb = (large_frames * large_len) as f64 / (1024.0 * 1024.0);
    println!(
        "BENCH_METRIC track=B name=ipc_overlapped_large_400x256KiB median_ms={large_ms:.2} mb_per_sec={:.1}",
        total_mb / (large_ms / 1000.0)
    );
}
