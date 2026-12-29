## Why

An unchanged directory can disappear from a size-limited mapping permanently. Oversize handling can also mark unseen edits as published.

## What Changes

- Separate published membership from cache residency.
- Validate captured revisions through oversize handling, publication and notification.

## Capabilities

### New Capabilities

- `directory-publication-membership` — Publish requested directories from a coherent working set.

### Modified Capabilities

None.

## Impact

Engine publication scheduling, snapshot mapping and client delivery tests. Preserve existing wire formats.
