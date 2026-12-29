## 1. Reproduce and baseline

- [x] 1.1 Measure per-volume counts, exports, encoded bytes, mappings retained, decode time and UI stalls for 100 identical requests on one and five populated volumes.
- [x] 1.2 Delay an older export and a client decode. Exercise below, at and above the payload limit with injectable small budgets plus a real-format sizing check.

## 2. Implement

- [x] 2.1 Use metadata-only lookups and separate recency updates from content changes while preserving demand fulfillment.
- [x] 2.2 Coalesce builds, validate source revisions before publication and retain a pending refresh when inputs change during a build.
- [x] 2.3 Enforce global count and encoded-size budgets. Reserve requested listings, reduce optional exports and surface unrecoverable oversized demand.
- [x] 2.4 Keep validation and full parsing off the UI thread with bounded ownership and stale-completion checks.

## 3. Verify

- [x] 3.1 Run publisher, snapshot format, shared view and engine concurrency tests. Verify failed publication, corrupt mapping, slow reader, retry and subsequent successful demand.
- [x] 3.2 Compare release-test directory exports, retained mapping bytes and input p95 under the same burst. Require zero redundant full serializations after warmup on the unchanged fixture.
