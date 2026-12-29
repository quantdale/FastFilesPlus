## Why

Repeated scans can rewrite identical rows, yet entries removed between scans can survive. This affects unprivileged indexing and compact search availability.

## What Changes

- Reconcile absences only on proven coverage.
- Skip redundant persistence, search maintenance and invalidations while preserving changed metadata.

## Capabilities

### New Capabilities

- `degraded-index-reconciliation` — Reconcile folder crawls with fewer redundant index writes.

### Modified Capabilities

None.

## Impact

Background crawler, pipeline, SQLite store, projection and search invalidation. Build on verify-background-crawl-completion.
