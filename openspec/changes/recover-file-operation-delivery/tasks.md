## 1. Reproduce and baseline

- [x] 1.1 Inject COM initialization failure before and after enqueue, failed worker wakes and failed terminal posts. Count outstanding operations, history tokens and actual mutations.
- [x] 1.2 Cancel a staged rename after creating a new sentinel at its original name. Also fail phase two of a cycle while an external writer occupies a restore target.

## 2. Implement

- [x] 2.1 Add explicit readiness, bounded admission, failed-start rollback and recoverable worker wakeup.
- [x] 2.2 Keep terminal outcomes until consumed or safely reconciled on teardown. Make duplicate delivery idempotent and avoid retaining superseded progress.
- [x] 2.3 Track rollback by identity and surface actual remaining locations, cleanup errors and non-retryable conflicts.

## 3. Verify

- [x] 3.1 Extend STA operation, two-phase rename and history tests in file_ops_and_preview_integration. Verify exact file contents, outstanding counts, recovery paths and at-most-once undo effects.
