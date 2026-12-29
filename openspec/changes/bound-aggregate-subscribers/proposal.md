## Why

A bounded job count still permits unlimited waiters. A late request can join a cancelled traversal or a read view predating its own submission.

## What Changes

- Fence coalescing by read revision and job state.
- Limit subscribers, retire obsolete callbacks and expose overload.

## Capabilities

### New Capabilities

- `aggregate-subscription-lifetime` — Bound folder aggregate subscribers and prevent stale or lost replies.

### Modified Capabilities

None.

## Impact

Aggregate coordinator, engine read sessions and UI request ownership. Preserve both result decoders.
