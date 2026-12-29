## 1. Reproduce and baseline

- [x] 1.1 Force the cold path with no ASCII prefilter, staged candidate fallback and deep sibling hits. Compare limits 1, 10 and 500 across increasing row counts. Count live records, copied name bytes, ancestor statements and RSS.
- [x] 1.2 Delay a nonzero partition until partition zero returns. Cancel during pooled execution, concurrent fallback and serial recovery and measure rows examined after cancellation.

## 2. Implement

- [x] 2.1 Evaluate bounded stable batches without duplicating staged FTS rows. Preserve snapshot isolation, clean failure and canonical fallback.
- [x] 2.2 Reuse parent paths within a bounded revision-aware cache and stop traversing cyclic or missing ancestry safely.
- [x] 2.3 Make remaining workers observe cancellation through join and fallback without weakening scoped reader lifetime guarantees.

## 3. Verify

- [x] 3.1 Run compact_search_integration, read-session tests and perf_campaign_bench. Compare ordered IDs, truncation, status and paths against exhaustive evaluation for every route.
- [x] 3.2 Report peak live candidates, memory slope, SQL probes, WAL lifetime and cancellation work on broad, selective and malformed-ancestry fixtures.
