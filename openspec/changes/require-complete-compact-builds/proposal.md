## Why

A nonempty prefix of a failed store read can be published as a fresh search index. Rebuilding also competes with interactive queries.

## What Changes

- Propagate stream and representation failures through publication.
- Measure and reduce blocking and duplicate counting during full builds.

## Capabilities

### New Capabilities

- `compact-build-integrity` — Accept only complete compact builds and control rebuild contention.

### Modified Capabilities

None.

## Impact

Index store, compact builder and engine pipeline. Extend guard-compact-index-freshness without changing the on-disk format by default.
