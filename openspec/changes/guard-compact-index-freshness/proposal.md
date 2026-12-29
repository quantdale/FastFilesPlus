## Why

A writer can commit after the build lock is released and before the new index clears the pending count. Shutdown can also label an earlier snapshot with a later database stamp.

## What Changes

- Publish a snapshot and acknowledge only the mutations it covers.
- Require matching volume coverage, rules and database state across rebuilds, shutdown and restart.
- Track persistence failures separately and retry with backoff.

## Capabilities

### New Capabilities

- `compact-index-freshness` — Consistent publication and persistence of compact search data.

### Modified Capabilities

None. This repository has no prior baseline specs.

## Impact

ff-engine index pipeline, lifecycle monitor and ff-indexstore cache metadata. Keep SQLite authoritative and preserve cold projection memory limits.
