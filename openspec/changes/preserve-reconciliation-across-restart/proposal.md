## Why

Losing the recovery mode can turn a partial rescan into a completed baseline. Large seen sets also cause repeated prefix rewrites while foreground requests wait.

## What Changes

- Persist recovery intent across crashes until the absence sweep commits.
- Keep expensive spill work outside shared state locks under a bounded merge policy.

## Capabilities

### New Capabilities

- `reconciliation-recovery-state` — Keep recovery pending through durable removal and bound spill work.

### Modified Capabilities

None.

## Impact

Engine volume sessions, index pipeline, store metadata and reconciliation scratch. Preserve compatibility with older stores.
