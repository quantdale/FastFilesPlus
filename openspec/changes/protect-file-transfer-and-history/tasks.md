## 1. Reproduce and baseline

- [x] 1.1 Add long-path fault fixtures for first-read denial, next-read failure, valid empty directories, reparse points and cancellation. Force the cross-device fallback without a second physical drive.
- [x] 1.2 Reproduce all-skip, mixed failure, Keep Both and repeated recycle cycles with disposable files and distinct simulated shell identities.

## 2. Implement

- [x] 2.1 Propagate enumeration errors in both extended helpers and reject unsupported link transfers before destination creation.
- [x] 2.2 Record each successful copy and restrict cleanup to verified unchanged entries. Inject a late addition and replacement between phases.
- [x] 2.3 Extend terminal events and the history reconciler with per-root outcomes. Preserve retryable items and consume tokens exactly once.
- [x] 2.4 Build inverses from actual destinations and new recycle identifiers. Surface any irreversible subset in the shell.

## 3. Verify

- [x] 3.1 Extend `file_ops_and_preview_integration` and core history tests. Assert sentinel contents, event counts and stack contents after every transition, including duplicate notifications.
- [x] 3.2 Run `cargo test -p ff-ui-core -p ff-ui` and measure a wide fallback tree for memory growth.
