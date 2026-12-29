## Why

Mixed allocation coverage can look exact and interrupted listings can look complete. Hard links can inflate apparent physical storage.

## What Changes

- Track enumeration errors and allocation coverage through both storage views.
- Preserve visible aliases while accounting for known shared storage once.

## Capabilities

### New Capabilities

- `storage-scan-accounting` — Distinguish partial listings, estimated allocation and shared file storage.

### Modified Capabilities

None.

## Impact

Local storage scanner, storage tree, Disk Map and Storage Analysis. Keep logical path counts explicit.
