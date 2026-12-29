## 1. Reproduce and baseline

- [x] 1.1 Instrument the scanner benchmark with intermediate build count and duration, live pending trees, first useful view and peak memory. Capture a baseline with a stalled consumer.
- [x] 1.2 Test rejected startup, no-tree termination, late updates, post failure, cancellation and close using a controllable UI receiver.

## 2. Implement

- [x] 2.1 Skip unchanged directory revisions and time intermediate builds from completion. Keep progress independent and make wide-directory traversal cancellable.
- [x] 2.2 Coalesce updates using one pending tree and wake, with terminal priority and race-safe rearming. Preserve freshness checks and release on failed posts or teardown.
- [x] 2.3 Handle admission failure and explicit terminal events for both views. Integrate the worker failure outcome from `make-worker-completion-reliable`.

## 3. Verify

- [x] 3.1 Assert bounded backlog during a paused UI pump, no lost final notification and equality with synchronous totals and rankings on fixed wide and deep trees.
- [x] 3.2 Run scanner and window-shell integration tests, `window_shell_handle_stability` and `perf_ui_bench`. Compare throughput, peak memory, cancellation and first-view latency.
