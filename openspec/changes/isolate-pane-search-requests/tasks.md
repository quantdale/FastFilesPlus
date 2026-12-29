## 1. Reproduce and baseline

- [x] 1.1 Simulate two panes, a shared client, out-of-order replies, navigation, disconnect and failed work admission. Record outstanding callback and worker counts.
- [x] 1.2 Use 501+ matches, hidden rows, tied keys and a largest item outside the default cap. Compare full ordered identities with exhaustive filtering.

## 2. Implement

- [x] 2.1 Fence engine and fallback lifetimes per pane. Capture request context and release superseded callbacks, including clear, close and navigation.
- [x] 2.2 Separate mode from coverage and handle empty, unavailable and partial results using the original scope.
- [x] 2.3 Propagate ordering and visibility through retrieval and rerun on policy change. Test older peers and explicit limits for unsupported modes.
- [x] 2.4 Bound fallback concurrency, check cancellation inside large scans and coalesce progressive results without losing completion.

## 3. Verify

- [x] 3.1 Run engine coordinator, compact_search_integration and shell tests across warm, disconnected, folder-watch and simulated privileged modes.
- [x] 3.2 Throttle UI delivery during rapid typing and count threads, retained callbacks, queued bytes, time to first and final result and obsolete deliveries. Confirm steady-state cleanup.
