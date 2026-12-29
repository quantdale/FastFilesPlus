## Why

A directory worker can install a watch after shutdown sweeps the watch table. Stale registrations can displace new owners and queue pressure can silently discard demand.

## What Changes

- Order shutdown around admission, worker completion and watch retirement.
- Protect newer owners and explicitly resolve queued requests under overload.

## Capabilities

### New Capabilities

- `directory-worker-lifecycle` — Retire directory watches, subscriptions and server callbacks safely across shutdown.

### Modified Capabilities

None.

## Impact

Engine UI server, watcher table, callback wiring, crawler and volume manager.
