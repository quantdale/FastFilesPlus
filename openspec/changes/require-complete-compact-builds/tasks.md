## 1. Reproduce and baseline

- [x] 1.1 Inject failure after one row and in a later volume. Lower representation limits in tests to trigger overflow without huge allocations.
- [x] 1.2 Profile checkpoint, digest, count, materialization, publication, peak RSS, WAL and concurrent read and write waits on mixed hot and cold volumes.

## 2. Implement

- [x] 2.1 Propagate read and representation failures from all builders. Reject partial output before publication, dirty acknowledgement or persistence.
- [x] 2.2 Integrate live fallback, bounded retries and durable rejection with guard-compact-index-freshness. Exercise shutdown after a failed build.
- [x] 2.3 Shorten the measured critical section using a consistent source revision. Reuse compatible counts where beneficial and correct the one-pass documentation.

## 3. Verify

- [x] 3.1 Run compact_search_integration, store tests and c3_engine_concurrency_probes with a paused build, concurrent commit, failed save and restart. Compare ordered IDs against exhaustive search.
- [x] 3.2 Repeat the cold benchmark and report lock delays, count work, wall time and peak RSS. Reject changes that violate the existing memory budget or source consistency.
