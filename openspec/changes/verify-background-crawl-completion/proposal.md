## Why

The default crawler can lose a batch, skip it during the deep pass and defer another attempt for 30 minutes. Separate breadth-first walks can also reuse synthetic file identifiers.

## What Changes

- Distinguish committed, partial, interrupted and failed scans.
- Make directory coverage depend on successful reads and writes, with bounded retry.
- Use consistent volume-local identities across passes and refreshes.

## Capabilities

### New Capabilities

- `background-crawl-progress` — Reliable completion of unprivileged indexing.

### Modified Capabilities

None. This repository has no prior baseline specs.

## Impact

ff-engine background crawler and its pipeline boundary. Preserve the non-elevated workflow and configured exclusions.
