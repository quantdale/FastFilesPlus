## Why

An open folder can keep showing old rows after a commit or enumeration failure. A watch can outlive its release.

## What Changes

- Refresh or invalidate previously requested listings when their source changes.
- Make errors, watch eviction and release observable and race safe.

## Capabilities

### New Capabilities

- `directory-snapshot-freshness` — Keep open folder listings consistent with their current source.

### Modified Capabilities

None.

## Impact

Engine working set, directory watcher and shell handling of failed listings.
