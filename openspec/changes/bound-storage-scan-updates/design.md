## Context

Static review of `217244d`. The following findings have source evidence and await runtime verification.

- U1 · Medium, cost unmeasured. `crates/ff-ui/src/features/parallel_storage_scanner.rs:393–506,1151–1203` rebuilds the reachable tree, copies names and runs rollups on a timer (750 ms by default), even without new directory data. `ff-ui-core/src/storage/tree.rs:864–1159` sorts child ranges and regenerates rankings. Timing starts before construction, so a slow build can immediately become due again.
- U2 · Medium. `ff-ui/src/shell/window_shell.rs:2029–2060` posts one boxed payload per callback. The single-scope cache at 565 bounds displayed trees, but several queued payloads can retain distinct trees before 5796–5846 consumes them.
- U3 · Medium. The shell sets both views to scanning at 2003–2013 and ignores the start result. The scanner can return false (1115–1130). The callback infers completion from a tree even though the final callback can have none (1206–1221). Normal explicit UI cancellation already invalidates the scan ID at 1665–1667.

## Goals / Non-Goals

Keep both views responsive and preserve the final rollups and single-scope cache. Avoid a wholesale incremental tree rewrite until measurements justify one.

## Decisions

1. Publish a monotonic directory revision and skip unchanged intermediate builds. Schedule from completion, keep cheap counters independent, and allow a final build regardless of cadence. Check cancellation within very wide directories.

2. Use a per-scan latest-value slot and one outstanding UI wake. Merge newer counters without dropping an undelivered tree. Terminal state wins. Synchronize take and rearm to avoid losing a wake, and release payloads on post failure, replacement or destruction.

3. Return an explicit terminal result for success, cancellation or failure and handle rejected starts synchronously. Preserve scan-ID and scope checks. Keep cancellation joins off the UI thread if timing demonstrates blocking, while retaining ownership through teardown.

## Risks / Trade-offs

Coalescing can hide progress → preserve the first useful snapshot and final state. Compare queued live tree counts, build time and peak memory with a deliberately stalled receiver. Avoid wall-clock-only CI assertions.
