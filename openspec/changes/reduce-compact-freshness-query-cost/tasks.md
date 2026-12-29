## 1. Reproduce and baseline

- [ ] 1.1 Trace I5–I6 grouped counts and engine lock waits across load, repeated verification, hot and cold rebuild and shutdown on unchanged and changing stores.
- [ ] 1.2 Inject I7 failures at prepare, row iteration and individual required fields. Include legitimate empty stores and same-count edits.

## 2. Implement and compare candidates

- [ ] 2.1 Make missing evidence ineligible for publication and restamping. Distinguish allocation hints from authoritative facts and preserve safe retry.
- [ ] 2.2 Avoid duplicate population scans on proven identical snapshots. Compare snapshot reuse against transactionally maintained counts only if warranted.
- [ ] 2.3 Move avoidable work outside shared state and revalidate generation and store ownership before acceptance.

## 3. Verify and decide

- [ ] 3.1 Exercise restart, rollback, incomplete recovery, deleted volumes, interrupted migration if applicable and old caches. Compare with a complete independent count and rebuild. Rerun I, J and K.
- [ ] 3.2 Report database steps, grouped calls, foreground wait, startup, shutdown, commit cost and WAL bytes for 0%, 1% and 100% churn.
