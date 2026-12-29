## 1. Reproduce and baseline

- [x] 1.1 Create a full-sort oracle with 500 larger videos plus a document, ties, sparse entries, recent cutoff boundaries and conflicting logical and physical order.
- [x] 1.2 Edit categories and toggle filters on a large tree. Record per-paint allocations, full-tree passes, peak cache bytes and input delay.

## 2. Implement

- [x] 2.1 Rank all eligible files, folders and recent entries before applying row limits. Preserve independent fields for logical, known allocated and estimated quantities.
- [x] 2.2 Connect committed categories to classification, define duplicate and unknown extension behavior and version affected caches.
- [x] 2.3 Move expensive rankings off paint with bounded scratch and stale-result rejection. Reuse valid results across tab switches.

## 3. Verify

- [x] 3.1 Exercise storage_analysis_view and storage_and_archive_integration across every tab, metric, custom category and a concurrent tree replacement. Compare ordered identities, counts and bars with the oracle.
- [x] 3.2 Repeat filter-switch measurements on a million-node synthetic tree and verify unchanged repaints trigger no full-tree computation.
