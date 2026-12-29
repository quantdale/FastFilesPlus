## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- R1 · High. `crates/ff-ui/src/shell/window_shell.rs:875–885,5518–5532,2159–2169,2244–2264` refreshes both folder panes on a generation. `crates/ff-ui/src/shell/file_list_view.rs:415–448` cancels rename and resets interaction state on replacement. The handler requests repaint without synchronizing all dependent views. An unrelated folder update can destroy a draft.

- R2 · Performance. `crates/ff-ui/src/shell/window_shell.rs:2172–2203,2343–2392` can enumerate a cache miss synchronously and request that path again. Folder filtering can clone or enumerate the directory per edit and build full items before testing matches. A slow device can therefore stall typing.

- R3 · Performance. `crates/ff-ui/src/shell/window_shell.rs:1684–1693,3234–3286,3630–3648,3687,3921` clones rows on sort, constructs selection data for inspector and status, and repeats sums during rendering and automation updates. Trace single-row and select-all costs separately.

## Goals / Non-Goals

Preserve navigation semantics and live metadata. Keep filesystem calls away from the message pump without moving HWND ownership.

## Decisions

1. Compare the relevant directory revision and display settings before replacing a pane. Restore focus, anchor, selection and edits by stable identity within the same folder. A missing identity invalidates the edit. Refresh inspector, commands and automation coherently.

2. Share an immutable listing with bounded latest-request workers, filter borrowed entries and materialize accepted rows only. Keep local fallback available on disconnect. Cancel stale delivery on navigation.

3. Sort in place or via a permutation, retain summaries and update selection deltas. Rebuild totals once on replacement. Full-row clones on every status query offer no extra consistency.

## Risks / Trade-offs

Path reuse can retarget an operation → cancel uncertain edits and never transfer an edit to a replacement at the same path.
