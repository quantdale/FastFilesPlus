## Why

A name can be allocated during parsing, cloned during downgrade, copied into successive serialized buffers, decoded into a vector and cloned again for storage.

## What Changes

- Reuse bounded frame and name storage on the service side.
- Remove redundant ownership transfers on the engine side with complete frame validation.

## Capabilities

### New Capabilities

- `mft-frame-allocation` — Reduce allocations and copies across MFT ingestion.

### Modified Capabilities

None.

## Impact

Optional indexing service, safe parser, protocol helpers and engine ingestion. Preserve both existing wire formats and retry cursors.
