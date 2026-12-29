## Why

The staged file fix still leaves a gap between validation and replacement. Directory cleanup relies on two path strings even when the original or destination has changed.

## What Changes

- Test the final name exchange and require a conflict if safe replacement cannot be established.
- Extend cleanup evidence to directories and their named data. Surface metadata failures accurately.

## Capabilities

### New Capabilities

- `fallback-commit-ownership` — Protect the approved name and directory payload through fallback moves.

### Modified Capabilities

None.

## Impact

Windows fallback operations, move manifests, conflict reporting and history. Preserve ordinary shell transfers.
