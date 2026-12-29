## Context

Static review of `217244d`. The following findings have source evidence and await runtime verification.

- F1 · High. In `crates/ff-ui/src/features/file_operations.rs:609–712`, an unsuccessful first directory enumeration falls through to success. A directory reparse point becomes an empty folder at 655–661. On the cross-device branch at 739–745, either result authorizes a fresh recursive delete (481–565). That second traversal can also encounter a new file never copied. These are conditional source-loss risks in the long-path fallback (2705–2739, 2912–2926).
- F2 · High. A skipped restore emits Completed with no failures (1875–1882, 1955–1962). `record_completed_event` (1274–1280) treats it as success. `ff-ui-core/src/file_ops.rs:657–689` transfers the whole pending operation. Redo of a recycle uses the original path (1424–1442), which may now belong to the file that caused the conflict.
- F3 · High. Keep Both can change the destination (2655–2669). Redo also recycles into a new shell item (1028–1044), but `record_history: false` and 3090–3131 discard the new identity. The next undo can use an obsolete PIDL.

## Goals / Non-Goals

Keep ordinary shell transfers and same-volume renames intact. Limit changes to fallback safety and session history.

## Decisions

1. Preserve native errors and positively distinguish an empty directory from a failed enumeration. Reject unsupported reparse points before creating a stand-in. A second unrestricted walk cannot prove what was copied. Keep a manifest of successfully copied entries and stable identities, verify through handles at cleanup, and remove directories only when empty. If identity or unchanged content cannot be established, retain the source and report partial completion.

2. Carry terminal per-root outcomes through the existing posted event. Resolve each token once, partition skipped and committed items, use the actual shell destination and refresh recycle identifiers. Omit unsafe inverses after replacement or ambiguous completion and explain that outcome. A single success boolean loses the evidence required for safe redo.

## Risks / Trade-offs

Manifest cost grows with the tree → measure peak memory on wide fixtures and stop safely on resource limits. Keep injected callback tests independent of the real Recycle Bin.
