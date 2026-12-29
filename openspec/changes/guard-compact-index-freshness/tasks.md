## 1. Reproduce and baseline

- [x] 1.1 Create barrier-driven tests in `compact_search_integration` for a concurrent commit, out-of-order publication and disabling then re-enabling a volume alongside a second volume.
- [x] 1.2 Add a temporary DB restart test covering a late same-count edit, failed final rebuild and first search before full initialization.

## 2. Implement

- [x] 2.1 Centralize eligibility and generation tracking for mutations and coverage changes. Make publication and pending acknowledgement consistent under the established lock order.
- [x] 2.2 Prevent stale saved generations replacing newer ones. Skip uncertain shutdown writes and invalidate unproven older cache stamps on startup.
- [x] 2.3 Return separate build and save outcomes, retain dirty state on write failure and test bounded retry with a fake clock.

## 3. Verify

- [x] 3.1 Verify restart after injected replacement failure, clean warm startup, dirty WAL fallback, no internal-artifact feedback loop and no duplicate hot projection.
- [x] 3.2 Run `compact_search_integration`, `c3_engine_concurrency_probes`, ff-indexstore cache tests and track A of `perf_campaign_bench`. Compare cold RSS, first-search latency and writer stalls.
