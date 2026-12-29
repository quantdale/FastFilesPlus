## Why

A small request can trigger volume counts and a full snapshot rebuild. Concurrent builds can finish out of order and oversized snapshots can stop updates.

## What Changes

- Coalesce work by content and enforce publication order.
- Budget encoded bytes, protect requested folders and handle publication failure.
- Move full decoding off the UI thread.

## Capabilities

### New Capabilities

- `directory-publication-budget` — Publish current directory generations within predictable resource limits.

### Modified Capabilities

None.

## Impact

Engine UI server, publisher, index metadata queries and UI shared snapshot reader. Directory mappings are separate from storage scan trees.
