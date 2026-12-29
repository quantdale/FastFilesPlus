## 1. Reproduce and baseline

- [x] 1.1 Pause A after its last cancellation check, finish B, resume A and fail the only final wake separately for Q5–Q6. Include both panes and close.
- [x] 1.2 For Q7–Q9 build scope and configured-sort oracles with 501+ hits, deep descendants, duplicate cached paths and a very wide directory. Capture retained path bytes and visited work.

## 2. Implement

- [x] 2.1 Fence slot writes by active pane epoch and generation and recover lost terminal wakes independently.
- [x] 2.2 Carry resolved scope and effective preferences through every fallback. Apply the shared comparator before the cap and accurately report limited coverage.
- [x] 2.3 Budget snapshot and live work together, limit deduplication and enumeration scratch and check for cancellation between batches.

## 3. Verify

- [x] 3.1 Compare ordered IDs and truncation with exhaustive evaluation on complete fixtures across scope, hidden state, Type ties, natural order, grouping and sort direction. Rerun E and Q.
- [x] 3.2 With a fake clock and stalled consumer, assert bounded checkpoints, exactly one live terminal and no late updates. Measure first and final latency and peak retained bytes as hits grow.
