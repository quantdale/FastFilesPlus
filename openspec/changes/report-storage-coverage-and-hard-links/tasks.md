## 1. Reproduce and baseline

- [x] 1.1 Force fallback enumeration to fail on the second page. Combine unknown allocation, known zero, sparse data and a denied nested folder. Capture both views and cache state.
- [x] 1.2 Create two aliases in separate folders on a disposable capable volume or use an identity double. Include same numeric ID on another volume and unsupported identity.

## 2. Implement

- [x] 2.1 Differentiate normal end from error and preserve partial coverage in the scan, cache and visible summaries.
- [x] 2.2 Keep measured bytes and estimated totals distinct across directory, extension and category aggregation.
- [x] 2.3 Preserve per-path logical counts and apply deterministic physical ownership for proven shared files. Handle alias removal, scope change and uncertain identity.

## 3. Verify

- [x] 3.1 Run scanner, storage_and_archive_integration and storage tree tests. Compare counts and totals with a reference on repeated scan orders and verify no reparse descent or placeholder hydration.
- [x] 3.2 Measure added I/O, peak identity memory and scan time on ordinary, alias-heavy and unsupported filesystems.
