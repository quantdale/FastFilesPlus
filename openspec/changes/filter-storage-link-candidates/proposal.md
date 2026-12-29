## Why

The scan retains identities and then reserves an exact map for the whole population. Alias resolution can also build two ancestor vectors per comparison.

## What Changes

- Use bounded duplicate screening before exact grouping.
- Right-size identity storage and reuse path comparison scratch under cancellation.

## Capabilities

### New Capabilities

- `storage-link-scratch` — Reduce hard-link scratch without weakening exact allocation accounting.

### Modified Capabilities

None.

## Impact

Scanner snapshot construction and UI-core rollup accounting. Preserve full volume and file identities, aliases and uncertainty.
