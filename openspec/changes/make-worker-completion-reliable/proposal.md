## Why

Both pools can wait forever after a thread fails to start or a worker unwinds. Search also relies on a stack callback remaining alive until every worker returns.

## What Changes

- Account for successfully admitted workers and complete or cancel each job exactly once.
- Enforce scoped lifetimes through panics and propagate job errors.
- Keep concurrent work bounded and measure steady-state cost.

## Capabilities

### New Capabilities

- `worker-completion` — Failure handling in search and storage worker pools.

### Modified Capabilities

None. This repository has no prior baseline specs.

## Impact

ff-engine compact search and ff-ui storage scanner internals. Preserve process separation and public search protocol.
