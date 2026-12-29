## Why

Cancelling a large scan can duplicate its entire tree three times. Category updates repeat tree work on the window thread, and a failed worker can leave rankings pending.

## What Changes

- Share immutable tree data through status changes and derive classification once per revision off the window thread.
- Settle ranking admission failures and worker exits with retryable state.

## Capabilities

### New Capabilities

- `storage-tree-sharing` — Keep storage refresh responsive and recover stalled rankings.

### Modified Capabilities

None.

## Impact

Storage tree cache, analysis and disk map views, scan delivery and performance harness.
