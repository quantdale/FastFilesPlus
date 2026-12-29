## 1. Reproduce and baseline

- [x] 1.1 Extend the simulated service in `r5_regressions` with A/B/C batches and distinct safe cursors. Fail B and inspect the next start request for both V1 and V2.
- [x] 1.2 Test checkpoint persistence failure, reconnect, split-frame interruption, completion failure and partial reconciliation removal with disposable SQLite data.

## 2. Implement

- [x] 2.1 Unify batch state transitions after decoding. Freeze both cursors on the first failure, drain the attempt and resume only at a safe committed prefix.
- [x] 2.2 Check the splitter against actual producer bounds. Ensure intermediate chunks cannot acknowledge the remaining suffix and keep golden wire layouts unchanged.
- [x] 2.3 Propagate explicit reconciliation and completion outcomes. Check attempt identity before success, timestamp updates and journal activation. Schedule bounded recovery.

## 3. Verify

- [x] 3.1 Verify a replay against a clean full scan after restart, absence of duplicate rows, unchanged success timestamps on failure and preserved entries on aborted reconciliation.
- [x] 3.2 Run `r5_regressions`, session-manager tests, `indexsvc_acceptance` and `wire_golden_compat` including peers with and without the attempt-start barrier.
