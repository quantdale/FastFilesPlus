## Why

The scanner repeatedly rebuilds and sorts full trees while a busy UI can retain a tree per queued message. Start failures can leave both storage views showing a scan that never began.

## What Changes

- Coalesce updates and avoid repeating expensive tree work without progress.
- Deliver explicit terminal states and release superseded trees promptly.
- Measure scan throughput, UI backlog and peak memory under a slow consumer.

## Capabilities

### New Capabilities

- `storage-scan-delivery` — Bounded progressive storage views and explicit completion.

### Modified Capabilities

None. This repository has no prior baseline specs.

## Impact

ff-ui storage scanner, window shell, Disk Map and Storage Analysis. Preserve final tree semantics and the single-scope cache.
