## Why

Direct replacement can truncate a good destination before a copy fails. A cross-volume move can remove its source after copying only the unnamed stream.

## What Changes

- Stage replacements and validate the published destination before source cleanup.
- Protect named streams and remove redundant work in the copy loop.

## Capabilities

### New Capabilities

- `fallback-destination-integrity` — Protect prior destinations and all file data during long-path transfers.

### Modified Capabilities

None.

## Impact

Extended copy and move fallback, manifest and transfer tests. Preserve shell and same-volume fast paths.
