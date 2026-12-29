## Why

The long-path move fallback can remove a source after an incomplete copy. Undo and redo can also target an unrelated file after a skipped or renamed restore.

## What Changes

- Propagate directory enumeration failures and reject unsupported link transfers before cleanup.
- Limit move cleanup to successfully copied, unchanged source entries.
- Reconcile history per committed item with actual destination names and fresh recycle identities.

## Capabilities

### New Capabilities

- `file-operation-integrity` — Source preservation and accurate undo and redo.

### Modified Capabilities

None. This repository has no prior baseline specs.

## Impact

ff-ui file operations, shell event handling and ff-ui-core history. Preserve the STA shell path and existing conflict choices.
