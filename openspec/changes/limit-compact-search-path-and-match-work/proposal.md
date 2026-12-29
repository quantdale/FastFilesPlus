## Why

A small result cap does not bound cached ancestor strings. Identical names under different parents can also repeat expensive expression evaluation.

## What Changes

- Limit path materialization for sorting and predicates.
- Evaluate a bounded, sample-driven cache for expensive name-only expression results within a single query.

## Capabilities

### New Capabilities

- `compact-search-scratch` — Bound path storage and avoid repeated name-only matching within one query.

### Modified Capabilities

None.

## Impact

Engine evaluation, compact folder resolution, ranking and focused search benchmarks. No cross-query result cache.
