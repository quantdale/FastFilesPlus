//! Physical spill traffic of a reconciliation pass, taken from the process I/O counters so that
//! different implementations can be compared.

use ff_indexstore::identity::FileId;
use ff_indexstore::reconciliation_seen::ReconciliationSeenSet;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct IoCounters {
    operations: [u64; 3],
    read_bytes: u64,
    write_bytes: u64,
    other_bytes: u64,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut core::ffi::c_void;
    fn GetProcessIoCounters(process: *mut core::ffi::c_void, counters: *mut IoCounters) -> i32;
}

fn io_bytes() -> (u64, u64) {
    let mut counters = IoCounters::default();
    // SAFETY: The pseudo handle is always valid and `counters` has the documented layout.
    let ok = unsafe { GetProcessIoCounters(GetCurrentProcess(), &raw mut counters) };
    assert_ne!(ok, 0);
    (counters.read_bytes, counters.write_bytes)
}

#[test]
#[ignore = "measurement"]
fn bench_reconciliation_spill_traffic() {
    const K_WARMUP: usize = 2;
    const K_TRIALS: usize = 9;
    const K_RUN_ENTRIES: u64 = 4096;
    for runs in [16u64, 31, 46, 91, 182, 364] {
        let total = runs * K_RUN_ENTRIES;
        let mut times = Vec::new();
        let (mut read, mut written) = (0, 0);
        let mut peak_scratch = 0;
        for trial in 0..K_WARMUP + K_TRIALS {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut set =
                ReconciliationSeenSet::new(dir.path().to_path_buf(), K_RUN_ENTRIES as usize * 16);
            let before = io_bytes();
            let start = std::time::Instant::now();
            // An odd multiplier permutes the key space, so runs are distinct and interleaved.
            for i in 0..=total {
                let key = i.wrapping_mul(0x9E37_79B9) & 0xFFFF_FFFF;
                assert!(set.insert(FileId::new(key, 0)));
            }
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            let after = io_bytes();
            assert_eq!(set.metrics().spill_count, runs);
            peak_scratch = set.metrics().peak_spill_bytes;
            read = after.0 - before.0;
            written = after.1 - before.1;
            if trial >= K_WARMUP {
                times.push(elapsed);
            }
        }
        times.sort_by(f64::total_cmp);
        println!(
            "BENCH_METRIC track=B6 name=spill_runs_{runs} median_ms={:.2} p95_ms={:.2} trials={K_TRIALS} warmup={K_WARMUP} written_bytes={written} read_bytes={read} written_per_record={:.1} peak_scratch_bytes={peak_scratch}",
            times[K_TRIALS / 2],
            times[K_TRIALS - 1],
            written as f64 / total as f64,
        );
    }
}
