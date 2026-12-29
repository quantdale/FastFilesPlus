## 1. Reproduce and baseline

- [x] 1.1 Complete two folder-mode crawls with delete, rename, unchanged, excluded and unreadable cases. Compare store, projection, candidate results and restart.
- [x] 1.2 Benchmark identical fixtures at 0%, 1% and 100% changed rows. Count entry writes, term maintenance, WAL bytes, compact rebuilds and search p95.

## 2. Implement

- [x] 2.1 Use confirmed coverage from verify-background-crawl-completion to record observed identities across phases and safely reconcile absences with concurrent mutations fenced.
- [x] 2.2 Classify committed effective changes using masks and null-safe comparisons. Preserve explicit candidate repair and transaction rollback behavior.
- [x] 2.3 Propagate effective changes to projection, term maintenance, planner statistics and compact freshness while retaining coverage credit for unchanged observations.

## 3. Verify

- [x] 3.1 Exercise interrupted sweeps, paused drives, late inserts, field masks, unknown allocation, Unicode rename, duplicate records and failed commits in crawler, store and engine tests.
- [x] 3.2 Compare every result with a clean rebuild and repeat the delta matrix. Require zero redundant term rewrites and compact invalidations on healthy identical rows.
