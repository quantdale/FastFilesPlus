## Why

Two arrays carry directory information at file cardinality. Finalization additionally builds full-length counts and cursors, and search scans 72-byte records.

## What Changes

- Measure directory-density-aware topology and working buffers.
- Evaluate separating infrequently read metadata only if the measured resident footprint warrants it.

## Capabilities

### New Capabilities

- `compact-topology-footprint` — Reduce the resident and peak cost of compact index navigation.

### Modified Capabilities

None.

## Impact

Index construction, accessors and compact cache validation. Preserve DFS record identity and all search behavior.
