## Why

Joining an old scan and rendering a new map can both occupy the window thread. A failed final notification can leave a finished scan looking active.

## What Changes

- Make terminal delivery recoverable and move waits away from foreground input.
- Bound map computation and memory while preserving stable user context across revisions.

## Capabilities

### New Capabilities

- `storage-interaction-lifetime` — Keep scan replacement and treemap rendering responsive within a pixel budget.

### Modified Capabilities

None.

## Impact

Storage scanner delivery, shell, Disk Map, treemap layout and rendering. Preserve device-thread affinity.
