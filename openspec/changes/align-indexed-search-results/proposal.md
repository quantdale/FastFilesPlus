## Why

The compact path selects path-sorted results by filename and ranks unknown allocation as a number. Users can see different top hits when live updates switch the engine to the read plane.

## What Changes

- Align ranking, tie breaks and early pruning with the canonical search order.
- Prevent regex prefilters from removing valid matches.
- Add differential tests and measure cost across serial and parallel evaluation.

## Capabilities

### New Capabilities

- `indexed-search-parity` — Equivalent matches and ordered results across search paths.

### Modified Capabilities

None. This repository has no prior baseline specs.

## Impact

ff-engine compact search, ff-search matchers and ranking, integration tests and benchmarks. Preserve request and response layouts.
