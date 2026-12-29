## Context

Static review of `217244d`. The following findings have source evidence and await runtime verification.

- A1 · High. `crates/ff-ui/src/features/archive_operations.rs:152–164` probes existence and returns the occupied first path on exhaustion. Compression then truncates via `File::create` (263–266). Extraction reuses directories (357, 388, 500) and calls recursive cleanup on any error (472–529), including ZIP errors before directory creation. A concurrent operation can own the selected path.
- A2 · High. ZIP and TAR use truncating file creation at 374 and 423. Two entries resolving to the same filename can be counted twice with only the final contents surviving.
- A3 · Medium. Compression opens output before traversing sources (209–226, 263–285). A destination inside a source can cause the writer to read its own output. Confirm via the synchronous API even if the UI normally chooses a sibling.

## Goals / Non-Goals

Retain ZIP, TAR and gzip support and established resource limits. No new conflict dialogs or archive formats.

## Decisions

1. Use atomic create-new or single-directory creation for each suffix. Retry only collisions, fail on exhaustion, and pass the reserved output to format handlers. A repeated exists check leaves the same race.

2. Keep an ownership guard through finalization. Close handles before cleanup and skip removal on ambiguous ownership. For extracted files use exclusive creation so filesystem alias rules decide collisions. Allow repeated directory declarations. Keep containment and budget checks before writing.

3. Reject destinations equal to or below any selected directory before reservation, accounting for normalized Windows aliases. Preserve normal compression alongside a source.

## Risks / Trade-offs

Some archives deliberately repeat entries → report the conflicting path and leave no successful partial result. Force collisions using a small test limit and a reservation barrier.
