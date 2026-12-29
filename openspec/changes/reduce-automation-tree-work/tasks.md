## 1. Reproduce and baseline

- [x] 1.1 Inspect actual focus and action resolution for folder, search and pane switch, including first attachment after focus has moved.
- [x] 1.2 Count descriptor builds, copied child IDs and sibling comparisons at 1,000, 10,000 and 50,000 rows with and without an attached client.

## 2. Implement

- [x] 2.1 Share stable scope and row identity between focus and tree publication. Reject stale providers after replacement.
- [x] 2.2 Gate unused construction and reuse unchanged structure while preserving demand initialization and selection events.
- [x] 2.3 Index sibling navigation over shared, lifetime-safe records. Keep offscreen children reachable in both directions.

## 3. Verify

- [x] 3.1 Extend uia_and_window_shell_integration and provider tests to traverse all rows, switch panes and remove a focused result mid-action.
- [x] 3.2 Compare total traversal operations as N doubles, selection latency and idle allocations. Confirm linear traversal and no full structural rebuild for a selection-only change.
