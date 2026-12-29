## Why

Thread startup or a failed window notification can strand queued work and undo state. A rollback failure can hide a user file under a temporary name.

## What Changes

- Only admit work to a viable worker and settle every accepted request.
- Expose unresolved staging locations and preserve actual identities during cancellation.

## Capabilities

### New Capabilities

- `file-operation-outcomes` — Keep operation queues, rollback and history consistent across worker and message failures.

### Modified Capabilities

None.

## Impact

File operation worker, batch rename, shell terminal handling and session history.
