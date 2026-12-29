//! B5: spill and merge work of a reconciliation pass must not hold up the rest of the engine, and
//! incomplete or superseded evidence must never authorize a removal.

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use ff_engine::index_pipeline::{IndexPipeline, ReconciliationPassOutcome};
use ff_indexstore::identity::{VolumeKey, VolumeRowId};
use ff_indexstore::reconciliation_seen::ReconciliationSpillStage;
use ff_protocol::records::{MftRecordFixedV2, MftRecordV2};
use ff_protocol::settings::VolumeSetting;
use ff_protocol::ui_protocol::IndexedSearchRequest;
use parking_lot::Mutex;

/// Long enough that only a hang reaches it.
const K_WATCHDOG: Duration = Duration::from_secs(20);
/// Sixteen 64-entry runs trigger the first merge, so this many records always merge.
const K_FILES: u64 = 3_000;

fn record(frn: u64, parent: u64, name: &str, dir: bool) -> MftRecordV2 {
    let file_name: Vec<u16> = name.encode_utf16().collect();
    MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: frn,
            parent_file_reference_number: parent,
            file_attributes: if dir { 0x10 } else { 0x20 },
            size_bytes: 64,
            allocated_size_bytes: 4096,
            file_name_length_chars: file_name.len() as u16,
            ..Default::default()
        },
        file_name,
    }
}

fn records(drive: &str, files: u64) -> Vec<MftRecordV2> {
    let mut out = vec![record(5, 5, drive, true)];
    out.extend((0..files).map(|i| record(1_000 + i, 5, &format!("item_{i:06}.txt"), false)));
    out
}

struct Fixture {
    dir: tempfile::TempDir,
    pipe: Arc<IndexPipeline>,
    busy: VolumeRowId,
    other: VolumeRowId,
    busy_records: Arc<Vec<MftRecordV2>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let pipe = Arc::new(IndexPipeline::new());
        assert!(pipe.open(&dir.path().join("b5.db").to_string_lossy(), None));
        pipe.set_reconciliation_seen_budget_bytes(1024);
        let mut rows = [1u8, 2].map(|n| {
            let row = pipe.resolve_volume(&VolumeKey::new([n; 16], u32::from(n)));
            assert!(pipe.set_volume_available(row, true, 1));
            pipe.set_volume_rules(
                row,
                VolumeSetting {
                    key: format!("{}:\\", char::from(b'B' + n)),
                    enabled: true,
                    rules: Vec::new(),
                },
            );
            row
        });
        rows.sort_by_key(|r| r.0);
        let busy_records = Arc::new(records("C:", K_FILES));
        assert!(pipe.apply_mft_batch_v2(rows[0], &busy_records));
        assert!(pipe.apply_mft_batch_v2(rows[1], &records("D:", 10)));
        Self {
            dir,
            pipe,
            busy: rows[0],
            other: rows[1],
            busy_records,
        }
    }

    /// Pauses the first merge. The receiver reports that it is paused, the sender releases it.
    fn pause_first_merge(&self) -> (Receiver<()>, Sender<()>) {
        let (paused_tx, paused_rx) = channel();
        let (release_tx, release_rx) = channel::<()>();
        let gate = Mutex::new(Some((paused_tx, release_rx)));
        self.pipe
            .set_reconciliation_spill_hook(Some(Arc::new(move |stage| {
                if stage == ReconciliationSpillStage::MergeRuns
                    && let Some((paused, release)) = gate.lock().take()
                {
                    paused.send(()).expect("test is waiting");
                    release
                        .recv_timeout(K_WATCHDOG)
                        .map_err(std::io::Error::other)?;
                }
                Ok(())
            })));
        (paused_rx, release_tx)
    }

    fn scan_in_background(&self) -> thread::JoinHandle<bool> {
        let (pipe, busy, records) = (
            Arc::clone(&self.pipe),
            self.busy,
            Arc::clone(&self.busy_records),
        );
        thread::spawn(move || pipe.apply_mft_batch_v2(busy, &records))
    }

    fn count(&self, row: VolumeRowId) -> u64 {
        self.pipe
            .get_volume_metadata(row)
            .map_or(0, |m| m.entry_count)
    }

    fn assert_no_scratch(&self) {
        assert_eq!(
            scratch_files(self.dir.path()),
            0,
            "scratch must be released"
        );
    }
}

fn scratch_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("fastfiles.recon.")
        })
        .count()
}

/// Runs `work` on its own thread and fails if it does not finish while the merge is paused.
fn must_finish<T: Send + 'static>(what: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = channel();
    thread::spawn(move || tx.send(work()));
    rx.recv_timeout(K_WATCHDOG)
        .unwrap_or_else(|_| panic!("{what} was blocked by the paused merge"))
}

#[test]
fn b5_paused_merge_lets_unrelated_work_progress() {
    let fx = Fixture::new();
    let (paused, release) = fx.pause_first_merge();
    fx.pipe.begin_reconciliation_pass(fx.busy);
    let scan = fx.scan_in_background();
    paused.recv_timeout(K_WATCHDOG).expect("merge must start");

    let (pipe, other) = (Arc::clone(&fx.pipe), fx.other);
    let hits = must_finish("a search", move || {
        let request = IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 10,
            query: "item_000003".encode_utf16().collect(),
            scope_path: Vec::new(),
        };
        pipe.search_indexed(&request, None, None).candidates.len()
    });
    assert_eq!(hits, 2, "both volumes hold that name");
    let pipe = Arc::clone(&fx.pipe);
    assert!(must_finish("a write to another volume", move || {
        pipe.apply_mft_batch_v2(other, &[record(9_999, 5, "foreground.txt", false)])
    }));
    let (pipe, busy) = (Arc::clone(&fx.pipe), fx.busy);
    assert!(must_finish("a status read", move || {
        pipe.is_reconciliation_pass_active(busy)
    }));

    release.send(()).expect("merge is waiting");
    assert!(scan.join().expect("scan"));
    assert_eq!(
        fx.pipe.finish_reconciliation_pass(fx.busy),
        ReconciliationPassOutcome::Completed
    );
    assert_eq!(fx.count(fx.busy), K_FILES + 1);
    fx.assert_no_scratch();
}

/// Removal must wait for evidence that was admitted before the freeze, otherwise rows recorded by
/// the paused batch would look absent.
#[test]
fn b5_sweep_waits_for_admitted_evidence() {
    let fx = Fixture::new();
    let (paused, release) = fx.pause_first_merge();
    fx.pipe.begin_reconciliation_pass(fx.busy);
    let scan = fx.scan_in_background();
    paused.recv_timeout(K_WATCHDOG).expect("merge must start");

    let (finished_tx, finished_rx) = channel();
    let (pipe, busy) = (Arc::clone(&fx.pipe), fx.busy);
    let finish = thread::spawn(move || {
        finished_tx
            .send(pipe.finish_reconciliation_pass(busy))
            .expect("test is waiting");
    });
    assert!(
        finished_rx
            .recv_timeout(Duration::from_millis(200))
            .is_err(),
        "the sweep must not decide before the evidence is recorded"
    );
    assert_eq!(fx.count(fx.busy), K_FILES + 1);

    release.send(()).expect("merge is waiting");
    assert!(scan.join().expect("scan"));
    assert_eq!(
        finished_rx.recv_timeout(K_WATCHDOG).expect("sweep ends"),
        ReconciliationPassOutcome::Completed
    );
    finish.join().expect("finish");
    assert_eq!(fx.count(fx.busy), K_FILES + 1, "every row was observed");
    let diag = fx
        .pipe
        .last_reconciliation_diagnostics(fx.busy)
        .expect("diagnostics");
    assert!(diag.evidence_wait_ms > 0.0);
    fx.assert_no_scratch();
}

#[test]
fn b5_superseded_merge_cannot_authorize_removals() {
    let fx = Fixture::new();
    let (paused, release) = fx.pause_first_merge();
    let old = fx.pipe.begin_crawl_reconciliation_pass(fx.busy);
    let scan = fx.scan_in_background();
    paused.recv_timeout(K_WATCHDOG).expect("merge must start");

    let (pipe, busy) = (Arc::clone(&fx.pipe), fx.busy);
    let new = must_finish("a newer pass", move || {
        pipe.begin_crawl_reconciliation_pass(busy)
    });
    release.send(()).expect("merge is waiting");
    assert!(scan.join().expect("scan"), "the rows themselves are stored");
    assert_eq!(
        fx.pipe.finish_crawl_reconciliation_pass(fx.busy, old),
        ReconciliationPassOutcome::NotActive
    );
    assert_eq!(fx.count(fx.busy), K_FILES + 1);
    fx.assert_no_scratch();

    // The newer pass stands on its own evidence, including records delivered twice.
    assert!(fx.pipe.apply_mft_batch_v2(fx.busy, &fx.busy_records));
    assert!(fx.pipe.apply_mft_batch_v2(fx.busy, &fx.busy_records[..500]));
    assert_eq!(
        fx.pipe.finish_crawl_reconciliation_pass(fx.busy, new),
        ReconciliationPassOutcome::Completed
    );
    assert_eq!(fx.count(fx.busy), K_FILES + 1);
    fx.assert_no_scratch();
}

#[test]
fn b5_scratch_failure_keeps_rows_until_a_trusted_retry() {
    for failing in [
        ReconciliationSpillStage::WriteRun,
        ReconciliationSpillStage::MergeRuns,
    ] {
        let fx = Fixture::new();
        fx.pipe
            .set_reconciliation_spill_hook(Some(Arc::new(move |stage| {
                if stage == failing {
                    Err(std::io::ErrorKind::StorageFull.into())
                } else {
                    Ok(())
                }
            })));
        // The last 100 files are gone from disk.
        let present = &fx.busy_records[..fx.busy_records.len() - 100];
        fx.pipe.begin_reconciliation_pass(fx.busy);
        assert!(fx.pipe.apply_mft_batch_v2(fx.busy, present));
        assert_eq!(
            fx.pipe.finish_reconciliation_pass(fx.busy),
            ReconciliationPassOutcome::Incomplete
        );
        assert_eq!(fx.count(fx.busy), K_FILES + 1, "{failing:?}");
        fx.assert_no_scratch();

        fx.pipe.set_reconciliation_spill_hook(None);
        fx.pipe.begin_reconciliation_pass(fx.busy);
        assert!(fx.pipe.apply_mft_batch_v2(fx.busy, present));
        assert_eq!(
            fx.pipe.finish_reconciliation_pass(fx.busy),
            ReconciliationPassOutcome::Completed
        );
        assert_eq!(fx.count(fx.busy), K_FILES + 1 - 100);
        fx.assert_no_scratch();
    }
}

#[test]
fn b5_volume_replaced_during_merge_keeps_the_new_rows() {
    let fx = Fixture::new();
    let (paused, release) = fx.pause_first_merge();
    let old = fx.pipe.begin_crawl_reconciliation_pass(fx.busy);
    let scan = fx.scan_in_background();
    paused.recv_timeout(K_WATCHDOG).expect("merge must start");

    let (pipe, busy) = (Arc::clone(&fx.pipe), fx.busy);
    let replacement = must_finish("forgetting the volume", move || {
        assert!(pipe.set_volume_available(busy, false, 2));
        assert!(pipe.forget_volume(busy));
        let row = pipe.resolve_volume(&VolumeKey::new([7; 16], 7));
        assert!(pipe.apply_mft_batch_v2(row, &records("C:", 5)));
        row
    });
    release.send(()).expect("merge is waiting");
    let _ = scan.join().expect("scan");
    assert_eq!(
        fx.pipe.finish_crawl_reconciliation_pass(fx.busy, old),
        ReconciliationPassOutcome::NotActive
    );
    assert_eq!(fx.count(replacement), 6);
    fx.assert_no_scratch();
}

/// Latency of a request for another volume while a large pass spills.
#[test]
#[ignore = "measurement"]
fn bench_b5_foreground_latency_during_spill() {
    for runs in [16, 31, 46, 91, 195] {
        measure_foreground_latency(runs);
    }
}

fn measure_foreground_latency(runs: u64) {
    const K_WARMUP: usize = 1;
    const K_TRIALS: usize = 7;
    let dir = tempfile::tempdir().expect("tempdir");
    let pipe = Arc::new(IndexPipeline::new());
    assert!(pipe.open(&dir.path().join("b5.db").to_string_lossy(), None));
    pipe.set_reconciliation_seen_budget_bytes(16 * 1024);
    let busy = pipe.resolve_volume(&VolumeKey::new([1; 16], 1));
    let other = pipe.resolve_volume(&VolumeKey::new([2; 16], 2));
    let all = records("C:", runs * 1024);
    assert!(pipe.apply_mft_batch_v2(busy, &all));
    assert!(pipe.apply_mft_batch_v2(other, &records("D:", 10)));
    let (mut scans, mut p95s, mut maxima) = (Vec::new(), Vec::new(), Vec::new());
    for trial in 0..K_WARMUP + K_TRIALS {
        pipe.begin_reconciliation_pass(busy);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (probe_pipe, probe_done) = (Arc::clone(&pipe), Arc::clone(&done));
        let probe = thread::spawn(move || {
            let mut waits = Vec::new();
            while !probe_done.load(std::sync::atomic::Ordering::Acquire) {
                let start = std::time::Instant::now();
                assert!(!probe_pipe.is_reconciliation_pass_active(other));
                waits.push(start.elapsed().as_secs_f64() * 1000.0);
                thread::sleep(Duration::from_micros(200));
            }
            waits.sort_by(f64::total_cmp);
            waits
        });
        let start = std::time::Instant::now();
        for batch in all.chunks(1024) {
            assert!(pipe.apply_mft_batch_v2(busy, batch));
        }
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        done.store(true, std::sync::atomic::Ordering::Release);
        let waits = probe.join().expect("probe");
        assert_eq!(
            pipe.finish_reconciliation_pass(busy),
            ReconciliationPassOutcome::Completed
        );
        if trial >= K_WARMUP {
            scans.push(elapsed);
            p95s.push(waits[(waits.len() - 1) * 95 / 100]);
            maxima.push(*waits.last().expect("samples"));
        }
    }
    for series in [&mut scans, &mut p95s, &mut maxima] {
        series.sort_by(f64::total_cmp);
    }
    let spills = pipe
        .last_reconciliation_diagnostics(busy)
        .expect("diagnostics")
        .seen_spill_count;
    println!(
        "BENCH_METRIC track=B5 name=foreground_during_spill records={} spills={spills} trials={K_TRIALS} warmup={K_WARMUP} scan_median_ms={:.2} scan_p95_ms={:.2} lock_wait_p95_ms={:.3} lock_wait_max_median_ms={:.3} lock_wait_max_ms={:.3}",
        all.len(),
        scans[K_TRIALS / 2],
        scans[K_TRIALS - 1],
        p95s[K_TRIALS / 2],
        maxima[K_TRIALS / 2],
        maxima[K_TRIALS - 1],
    );
}
