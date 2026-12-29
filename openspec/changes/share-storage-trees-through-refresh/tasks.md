## 1. Reproduce and baseline

- [x] 1.1 For S8–S9 measure shared tree allocations and dispatch time across cancel, failure, stale delivery and two category commits with several cached scopes.
- [x] 1.2 For S10 inject spawn failure and unexpected exit during a key change. Attempt the same selection again without rescanning.

## 2. Implement

- [x] 2.1 Share tree payloads on coverage transitions and restrict each status update to its matching scan and scope.
- [x] 2.2 Coalesce off-thread classification by tree and committed rules. Prevent duplicate derivation and stale publication across cache, map and analysis.
- [x] 2.3 Handle ranking admission and worker failure with explicit retryable settlement, including superseded keys.

## 3. Verify

- [x] 3.1 Check coverage, colors, labels, category totals, hit testing and ranking against exhaustive references. Count bulk copies, classification passes and filesystem walks. Rerun A4–A6, U and S4–S7.
- [x] 3.2 Extend the existing slow-consumer benchmark through real shell cancellation and preference commits. Report distinct retained trees, peak private bytes and p95 input delay.
