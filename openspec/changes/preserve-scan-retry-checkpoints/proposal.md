## Why

A later successful MFT batch can move the retry cursor past an earlier failed batch. Completion and reconciliation can be announced even when their store operations fail.

## What Changes

- Advance resume state only over a contiguous committed prefix for both batch versions.
- Gate scan success, journal activation and reconciliation timestamps on durable outcomes.
- Cover retry and restart using simulated service frames.

## Capabilities

### New Capabilities

- `volume-scan-checkpoints` — Durable scan progress and safe retries.

### Modified Capabilities

None. This repository has no prior baseline specs.

## Impact

ff-engine volume session manager and index pipeline, with ff-indexsvc cursor compatibility tests. Keep current frame sizes and protocol versions.
