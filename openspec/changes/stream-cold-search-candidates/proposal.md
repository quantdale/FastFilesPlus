## Why

The cold search path clones a volume of candidate rows before evaluating them. Other search partitions can miss cancellation after the caller finishes its own slice.

## What Changes

- Process stable batches with bounded parent lookup reuse.
- Keep cancellation observable during long reads and uneven partitions.

## Capabilities

### New Capabilities

- `search-working-memory` — Bound cold search memory and keep cancellation responsive across all partitions.

### Modified Capabilities

None.

## Impact

Engine live and compact search, index read sessions and performance campaign. Preserve ordered results.
