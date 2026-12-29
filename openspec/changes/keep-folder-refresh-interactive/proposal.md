## Why

A generation unrelated to the current pane can clear selection and interrupt renaming. Slow reads and repeated full-list work compete with input.

## What Changes

- Preserve interaction state across same-folder refreshes.
- Bound foreground work for loading, filtering, sorting and selection.

## Capabilities

### New Capabilities

- `interactive-folder-refresh` — Preserve folder interaction while listings change.

### Modified Capabilities

None.

## Impact

Window shell, file list, inspector and status bar. Keep the existing engine boundary.
