## 1. Reproduce and baseline

- [x] 1.1 Trace V1 and V2 frames through the real client callback to the inspector with the G1 fixture, partial, missing, zero and large values.
- [x] 1.2 Pause deep and wide hot and cold traversals. Record SQL statements, peak traversal state, lock time and same-connection cancel latency.

## 2. Implement

- [x] 2.1 Replace the positional UI boundary with named values and implement exact, partial and unavailable presentation.
- [x] 2.2 Request the current selection on both warm and cold paths. Gate delivery on pane lifetime and current identity, including cancellation and admission failure.
- [x] 2.3 Bound and coalesce traversal on a consistent read view. Keep pipe dispatch and unrelated writes independent of the walk.

## 3. Verify

- [x] 3.1 Exercise rapid A→B→A selection, identical paths in separate panes, replacement, cycles and disconnect. Compare hot and cold totals with an independent tree walk.
- [x] 3.2 Run protocol_acceptance, c3_engine_concurrency_probes and uia_and_window_shell_integration with the new cases. Compare latency and peak state against the baseline.
