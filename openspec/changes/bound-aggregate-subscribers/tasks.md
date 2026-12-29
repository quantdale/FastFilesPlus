## 1. Reproduce and baseline

- [x] 1.1 Pause after the worker observes cancellation and before waiter extraction, then submit the same key from a second client. Repeat across a committed subtree edit.
- [x] 1.2 Hold a traversal and submit repeated identical requests. Record per-client pending callbacks, active waiters, peak reply bytes and unrelated request latency.

## 2. Implement

- [x] 2.1 Make cancellation close admission atomically and fence sharing by read revision. Provide a successor traversal or explicit terminal failure.
- [x] 2.2 Enforce finite active and queued subscriber budgets. Bound completion fan-out and client retention through timeout, replacement, disconnect and overload.

## 3. Verify

- [x] 3.1 Extend c3_engine_concurrency_probes and client tests with late subscribers and a draining second client. Compare final totals to direct reads and verify all pending counts reach zero.
