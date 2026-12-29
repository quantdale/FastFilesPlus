## Why

Slow clients can accumulate replies and starve state updates. Synchronous writes can block the shell and failed sessions can retain resources.

## What Changes

- Bound reply queues and ensure notification progress.
- Handle spawn, write and shutdown failure on both endpoints.
- Keep transport waits off the UI thread.

## Capabilities

### New Capabilities

- `ui-transport-lifecycle` — Bound pipe backlog and retire failed connections promptly.

### Modified Capabilities

None.

## Impact

Engine UI server, client session lifecycle and IPC regression fixtures. Preserve response correlation and frame boundaries.
