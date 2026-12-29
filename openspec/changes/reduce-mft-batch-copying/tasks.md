## 1. Reproduce and baseline

- [ ] 1.1 For V4–V6 trace allocations and copied bytes separately in parsing, downgrade, encoding, decode and change conversion on both negotiated versions.
- [ ] 1.2 Generate independent fixtures for root, short, long and mixed UTF-16 names, batch boundaries, split retries and malformed final records.

## 2. Implement and compare candidates

- [ ] 2.1 Reduce parser ownership churn with bounded reusable storage while retaining safe parsing and validation.
- [ ] 2.2 Encode directly into bounded frame storage without redundant legacy clones. Keep ownership until send completion and preserve last-safe cursor semantics.
- [ ] 2.3 Remove avoidable receiver name clones without applying partially validated input. Verify lifetime across retries and existing callers.

## 3. Verify and decide

- [ ] 3.1 Compare valid wire bytes and stored identities for both protocols. Fault each split, cancellation, short write and invalid count or length. Rerun V1–V3 and reconciliation checks.
- [ ] 3.2 Report allocations per record, bytes copied, CPU, records per second, peak concurrent memory and capacity after one outlier. Keep the existing service boundary.
