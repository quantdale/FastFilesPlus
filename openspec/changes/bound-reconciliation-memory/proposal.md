## Why

Reconciliation retains several volume-sized collections and performs the sweep under the pipeline mutex. Per-chunk commits also precede compact invalidation.

## What Changes

- Bound tracking and removal working sets.
- Allow foreground progress and synchronize visibility with each committed chunk.

## Capabilities

### New Capabilities

- `reconciliation-resource-budget` — Limit reconciliation memory and writer stalls without weakening deletion safeguards.

### Modified Capabilities

None.

## Impact

Pipeline, durable store, crawler and service reconciliation. Retain coverage and retry contracts.
