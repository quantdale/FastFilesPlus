## Why

Adding a volume can save unrelated draft edits. Failed saves can look successful and several visible controls lack matching behavior.

## What Changes

- Separate draft edits from committed changes and expose partial failures.
- Avoid overwriting newer preferences and honor sorting, scope, terminal and preview choices.

## Capabilities

### New Capabilities

- `settings-commit-behavior` — Persist settings deliberately and honor saved preferences.

### Modified Capabilities

None.

## Impact

Settings dialog, shell, list comparator and existing feature dispatch. Preserve settings file compatibility.
