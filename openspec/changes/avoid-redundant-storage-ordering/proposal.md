## Why

Progressive builds can sort every sibling range and build three global heaps. An unfiltered ranking job then visits the tree again for closely related results.

## What Changes

- Reduce data movement and cancellation gaps in wide sibling sorts.
- Share compatible ranking work and limit expensive intermediate rebuilds while preserving first and final delivery.

## Capabilities

### New Capabilities

- `storage-rollup-work` — Avoid repeated full-tree ordering and leaderboard work.

### Modified Capabilities

None.

## Impact

Storage rollups, scanner scheduling, analysis and disk map. Depends on the current storage sharing and ranking contracts.
