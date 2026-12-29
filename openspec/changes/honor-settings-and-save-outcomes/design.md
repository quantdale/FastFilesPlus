## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- E1 · High. `crates/ff-ui/src/features/settings_dialog.rs:2760–2777` saves the draft and reloads indexing when adding a volume. Prior page edits can survive Cancel. `commit_and_close:1833–1849` discards settings and shortcut write outcomes before notifying and hiding. `crates/ff-ui/src/shell/window_shell.rs:2758,2856,4430` also writes shell settings, risking a stale full save from another window.

- E2 · Medium. Compare `crates/ff-ui/src/features/settings_dialog.rs:1713–1799` with `crates/ff-ui/src/shell/file_list_view.rs:529–605` and `crates/ff-ui/src/shell/window_shell.rs:2270–2281,2838–2842,3288–3312`. Folder grouping and natural sort are hardwired, the terminal preference is passed as empty, and saved default scope and preview enablement need checks at their entry points. `crates/ff-ui/src/features/quick_actions.rs:637–708` already accepts the terminal preference.

## Goals / Non-Goals

Honor existing settings without adding controls or changing unrelated window state. Preserve existing configuration and shortcut formats.

## Decisions

1. Stage volume additions with the rest of the draft. Commit on confirmation. Check each serialization and write, report any partial success and keep failed edits retryable. Individual atomic replacements do not guarantee an atomic pair.

2. Merge only changed fields against current committed settings with serialized writers. Refresh other windows on successful commits and avoid unconditional close-time overwrite.

3. Read committed preferences at their actual consumers. Apply scope as a default without overwriting an explicit pane choice. Prevent automatic preview work when disabled and use the existing launcher choices.

## Risks / Trade-offs

Two windows may edit the same field → define a deterministic conflict policy and test stale saves, cancellation and retry after partial persistence.
