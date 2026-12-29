## Why

The service can exit a journal reader while the engine still believes it is active. An advertised tail can be stored ahead of unapplied changes.

## What Changes

- Recover from reader failure and reject obsolete streams.
- Persist only justified resume positions and verify chunk boundaries.
- Limit feedback suppression to engine-owned artifacts.

## Capabilities

### New Capabilities

- `journal-stream-recovery` — Keep journal liveness and durable replay positions truthful.

### Modified Capabilities

None.

## Impact

Privileged reader, service connection and engine volume sessions, store checkpoints and change filtering. Keep legacy peers and folder mode usable.
