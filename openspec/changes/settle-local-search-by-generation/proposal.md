## Why

Two local workers can lose a final result. Fallback can include descendants outside the selected scope and choose the wrong 500 winners while retaining paths for discarded hits.

## What Changes

- Bind terminal delivery to each active pane request and recover failed wakes.
- Apply the effective comparator and scope before truncation. Bound traversal and match retention.

## Capabilities

### New Capabilities

- `local-search-delivery` — Deliver current local results with the requested ordering and scope.

### Modified Capabilities

None.

## Impact

UI search coordinator, pane settings, folder enumeration and result delivery. Keep the engine optional.
