## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- O1 · High. `crates/ff-ui/src/features/file_operations.rs:2335–2369,2373–2404,2551–2612` returns startup success before STA initialization. A failed COM initialization drains a point-in-time queue and exits. Future enqueue can see thread ID zero. A failed wake post is ignored. Work can remain pending indefinitely.

- O2 · High. `crates/ff-ui/src/features/file_operations.rs:2077–2097,2142–2163` drops the terminal envelope on failed post. `crates/ff-ui/src/shell/window_shell.rs:5980–6005` owns history reconciliation. A successful move or undo can therefore lack its only completion record, leaving pending history and UI state inconsistent.

- O3 · High. `crates/ff-ui/src/features/file_operations.rs:3052–3125` ignores restore errors when cancelled during staging, then classifies all roots as retryable. An original path recreated by another writer can strand the real file under .ff_batch_*.tmp. At 3160–3207 some later rollback failures report only the source. Retrying by source name could operate on the new occupant.

## Goals / Non-Goals

Apply to the STA file-operation queue and two-phase batch rename. Keep F’s per-root outcomes and ordinary partial-success behavior.

## Decisions

1. Admit requests against explicit worker readiness or settle them on failed initialization. Use a durable in-process queue with recoverable wakeup and finite admission. Keep UI notification separate from ownership of terminal state.

2. Reconcile history exactly once using an operation identity, regardless of retrying or coalescing the notification. Do not re-execute a filesystem operation to recover a lost message.

3. Track each staged file through commit or rollback by identity. Surface its actual recovery location and cleanup error if restoration cannot be confirmed. Suppress automatic retry against a replacement.

## Risks / Trade-offs

Retrying notifications can duplicate delivery → test repeated wakes, shutdown and failure after a committed subset. Never overwrite a conflicting occupant to force rollback.
