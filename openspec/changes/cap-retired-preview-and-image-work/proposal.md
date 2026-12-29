## Why

Preview shutdown can accumulate handles behind one blocked worker. Image cache destruction can block the window and a single bitmap can exceed the configured byte limit.

## What Changes

- Bound retirement across repeated controller lifetimes and recover reaper startup failure.
- Separate UI-owned graphics teardown from stalled native extraction. Enforce per-item admission.

## Capabilities

### New Capabilities

- `shell-resource-retirement` — Bound retired providers and native image memory.

### Modified Capabilities

None.

## Impact

Preview controller, local image caches, native handle accounting and teardown tests.
