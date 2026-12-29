## 1. Reproduce and baseline

- [x] 1.1 Add deterministic per-pool injection for zero and partial thread creation, a failed partition and caller unwind. Use isolated pool instances and bounded test watchdogs.
- [x] 1.2 Capture warm and concurrent search and scanner baselines with the release-test fixtures before changing dispatch.

## 2. Implement

- [x] 2.1 Make search capacity reflect live workers. Replace unchecked callback lifetimes with scoped execution and propagate errors from the busy-pool fallback.
- [x] 2.2 Guarantee search cleanup and reader completion through unwind. Verify with a held reader and a drop observer.
- [x] 2.3 Repair scanner worker reservations on spawn failure. Provide a no-worker path for synchronous and asynchronous scans.
- [x] 2.4 Settle job obligations on failure, wake peers and restore capacity. Handle coordinator startup failure without leaking the active session.

## 3. Verify

- [x] 3.1 Stress cancellation, teardown and a successful next job under bounded timeouts. Check identical hit sets or tree totals for successful runs.
- [x] 3.2 Run parallel pool tests, `c4_storage_archive_cloud_edge_cases`, and both release-test benchmarks. Report p95 latency, throughput and peak thread count.
