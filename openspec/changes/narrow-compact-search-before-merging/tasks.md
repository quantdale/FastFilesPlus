## 1. Reproduce and baseline

- [ ] 1.1 Build M4 repeated-hit and miss fixtures with 10, 1,000 and 100,000 mixed children. Record segment comparisons and cache cost for both warm and one-shot requests.
- [ ] 1.2 For M5–M6 hold the target subtree fixed while growing unrelated volumes through the 65,536 and 131,072 candidate thresholds. Count posting reads, temporary capacity and cancellation steps.

## 2. Implement and compare candidates

- [ ] 2.1 Compare a byte-limited resolved-path cache with demand-triggered directory lookup. Preserve first-child and generation semantics.
- [ ] 2.2 Narrow proven subtrees before intersecting and unioning sorted lists. Preserve exceptional, pruned and direct-child cases.
- [ ] 2.3 Add cancellation checkpoints and an exact fallback on scratch exhaustion, including planning before the worker pool starts.

## 3. Verify and decide

- [ ] 3.1 Compare ordered IDs and truncation with exhaustive evaluation for OR, duplicates, mixed case, Unicode, renamed scopes and unavailable volumes. Rerun S1–S3 and M1–M3.
- [ ] 3.2 Report p50 and p95, planning allocations, posting visits, retained bytes and cancellation work across cold, hot and unrestricted queries.
