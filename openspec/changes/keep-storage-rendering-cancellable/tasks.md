## 1. Reproduce and baseline

- [x] 1.1 Fail the last UI wake after an intermediate tree. Pause final rollup and simulate a stuck directory read during replacement and close.
- [x] 1.2 Profile resize, zoom and progressive revision bursts at multiple DPI scales. Count CPU bakes, retained trees, scratch and texture bytes, upload retries and message-pump delay.

## 2. Implement

- [x] 2.1 Recover terminal outcomes without retaining abandoned trees. Retire blocked scans off the foreground thread with bounded replacement and cancellation during final work.
- [x] 2.2 Apply one combined pixel and byte budget. Render only current CPU work and install matching geometry and device resources together with bounded failure recovery.
- [x] 2.3 Restore identity-backed zoom and selection on same-scope revisions, falling back to a valid ancestor after removal.

## 3. Verify

- [x] 3.1 Extend scanner, disk_map_view and perf_ui_bench fixtures with real progressive delivery, slow consumption and device failure. Verify terminal settlement, hit accuracy and stable memory after multiple scope changes.
- [x] 3.2 Compare p95 input delay, final-image latency, peak memory and time to release cancelled scans. Confirm no old result crosses scope or device generation.
