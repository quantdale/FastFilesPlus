## Why

Thousands of tiny directories retain unused vector capacity. Wide directories can queue a full extended path for every child and snapshots copy names again.

## What Changes

- Compact published directory data and budget pending traversal paths.
- Reduce overlapping name buffers with lossless ownership and explicit capacity failure.

## Capabilities

### New Capabilities

- `storage-scan-staging` — Reduce staging and queued path memory during storage scans.

### Modified Capabilities

None.

## Impact

Parallel storage scanner and storage name accessors. Coordinate with the pending tree-sharing work without altering scan coverage or permissions.
