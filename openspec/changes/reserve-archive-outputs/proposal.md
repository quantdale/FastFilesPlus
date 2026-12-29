## Why

A name selected by checking existence can belong to another operation by the time it is opened or removed. Extraction also silently overwrites duplicate output names.

## What Changes

- Reserve new output files and directories exclusively across all supported formats.
- Reject duplicate file destinations, file/directory conflicts and self-inclusion.
- Limit cancellation and error cleanup to owned output.

## Capabilities

### New Capabilities

- `archive-output-ownership` — Exclusive archive creation and extraction.

### Modified Capabilities

None. This repository has no prior baseline specs.

## Impact

ff-ui archive operations and integration fixtures. Keep existing path checks, byte budgets, cancellation and suffix conventions.
