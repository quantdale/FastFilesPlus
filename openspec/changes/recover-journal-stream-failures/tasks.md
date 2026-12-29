## 1. Reproduce and baseline

- [x] 1.1 Use a fake service to inject open, geometry, read, parse and worker failures before and after subscription acknowledgement. Record engine and service ownership.
- [x] 1.2 Script a backlog, split batches and restart at every boundary. Include first open, matching journal, ID replacement, durable write failure and filtered tails.

## 2. Implement

- [x] 2.1 Differentiate cancellation and failure, reap dead readers and recover eligible sessions with bounded backoff and compatible legacy behavior.
- [x] 2.2 Fence stale frames and gate durable progress on committed coverage. Persist invalidation before trusting a changed journal and check position-write outcomes.
- [x] 2.3 Define and test the resume convention for intermediate and final chunks. Prevent skipped unsent records and repeated side effects.
- [x] 2.4 Limit feedback suppression to proven engine locations. Exercise same-basename edits, moves and removals inside and outside those locations.

## 3. Verify

- [x] 3.1 Run service reader tests, engine_smoke and r5_regressions with both supported record paths, pause, removal, late frames and reconnect. Compare restart state to a clean scan.
- [x] 3.2 Observe managed save cycles to rule out rebuild loops. Verify capped retry rates and a single live reader per eligible volume after recovery.
