## Why

Scrolling past images before conversion leaves native resources outside the converted cache budget. Reusing paths can show obsolete images.

## What Changes

- Bound queued, active and completed image work through shutdown.
- Deduplicate requests and invalidate stale successes and failures.

## Capabilities

### New Capabilities

- `shell-image-lifetime` — Bound native image ownership and refresh replaced content.

### Modified Capabilities

None.

## Impact

Thumbnail and icon caches, shell drawing and inspector preview. Respect existing placeholder and preview policy.
