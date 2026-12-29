# FastFiles+ implementation review

Reviewed `git diff 217244d...628b4d1` and the corresponding 32 commits across 73 files. The earlier 31 OpenSpec changes show 216 checked tasks. The new [implementation prompt](APPLY-PROMPT.md) tracks **27 follow-up findings across seven changes**, with 15 requirements, 38 scenarios and 49 unchecked tasks. Each design includes the relevant code locations and failure sequence. The two review sections below provide independent checks of the same work and overlap the 27 findings.

This was a static review. The implementation commits below locate the affected work. Some findings are omissions in existing behavior, so the commit references alone do not establish when each bug first appeared. No application code, tests or benchmarks were run or changed. File-system outcomes for X6 and X7 require provider-specific confirmation. Memory figures and speedups require measurement.

| Order | Design and evidence | IDs | Related commits | Verification focus |
| --- | --- | --- | --- | --- |
| 1 | [`guard-fallback-replacement-at-publish`](changes/guard-fallback-replacement-at-publish/design.md) | X5–X8 | 5e39fb6 | Check directory identity, named data, publication races and metadata outcomes. |
| 2 | [`preserve-reconciliation-across-restart`](changes/preserve-reconciliation-across-restart/design.md) | J5, B5–B6 | 1c43cf8, de0d430 | Recover interrupted reconciliation and reduce repeated merges under the shared lock. |
| 3 | [`publish-requested-directory-revisions`](changes/publish-requested-directory-revisions/design.md) | P5–P8 | 31af704 | Deliver omitted directories and close publication and waiter races. |
| 4 | [`settle-local-search-by-generation`](changes/settle-local-search-by-generation/design.md) | Q5–Q9 | 76e748d, 48721ba | Preserve terminal results, requested scope, correct top 500 and bounded scratch. |
| 5 | [`bound-folder-worker-lifetimes`](changes/bound-folder-worker-lifetimes/design.md) | R4–R7 | 92cc372, 76e748d | Settle missing workers and lost posts, avoid blocking close and duplicate UI sorting. |
| 6 | [`cap-retired-preview-and-image-work`](changes/cap-retired-preview-and-image-work/design.md) | H8–H11 | 5348c45, e774962 | Bound retired workers, recover reaper failure and enforce image budgets. |
| 7 | [`share-storage-trees-through-refresh`](changes/share-storage-trees-through-refresh/design.md) | S8–S10 | 9cd6aa0, 405f965, 628b4d1 | Avoid duplicate tree copies and classification work, recover failed ranking jobs. |

## How to interpret memory findings

- **Potential process-lifetime retention** — H9 can leave handles queued indefinitely after reaper startup failure. H8 allows a blocked join to delay cleanup of later completed workers. Measure handles and worker counts while stalled and after release.
- **Peak and retained memory** — S8–S9 can duplicate large arrays across live consumers. Q9 retains paths during a search. H11 can breach a byte limit with one image. These cases need allocation and lifetime measurements before calling them permanent leaks.
- **Latency and progress** — B5–B6 describe deterministic work amplification and contention. R6 and H10 depend on providers that do not return promptly. Test with barriers and an independent foreground request, then measure release performance.

[SpaceTide comparison](SPACETIDE-REVIEW.md) documents direct applications and optional experiments. Rust paths below start at `crates/`. Original acceptance text is in the named changes under `openspec/changes/`.

## Standards

**Hard breaches of documented behavior**

- **High — lost terminal search result.** `ff-ui/src/shell/search_worker.rs:124–145,470–471,822–844` protects only `prev.generation == update.generation`. Pause A after the cancellation check, submit B, let B publish its final batch and resume A before UI drain. A overwrites B. `window_shell.rs:7048–7055` consumes and rejects A, leaving B loading indefinitely. Separately, a failed final wake resets `woken` and the caller ignores publication failure. Test both against “Slow consumer” in [pane search](changes/isolate-pane-search-requests/specs/pane-search-lifecycle/spec.md).
- **High — incorrect top 500.** `search_worker.rs:207–286` duplicates the comparator, hardwiring folder grouping and natural order. `window_shell.rs:3360–3379,7063–7072` passes neither preference and installs ordered results. With grouping disabled, 500 matching directories exclude an alphabetically earlier file. Descending Type reverses name ties in `file_list_view.rs:1045–1070` but keeps them ascending in the heap. Violates “Effective preferences” and “Search membership and bounded progress.” Compare with the configured full sort.

**Judgment calls**

- **High — shutdown hang.** `window_shell.rs:5501–5507` shuts down both workers synchronously. `folder_worker.rs:455,505` and `search_worker.rs:539,760` join despite potentially stalled enumeration. Gate the enumerator and test destruction before releasing it. Two stalled reads also exhaust either pool.
- **Medium — retained memory and missed deadlines.** `search_worker.rs:621,681–712,747–760` keeps a lowercased path for every match, including evictions. The snapshot pass ignores the 25,000-entry and 1,400 ms walk budgets. Full directory enumeration precedes budget checks. Measure peak temporary bytes and first and final delivery on broad cached searches and single wide directories.
- **Medium — duplicate sorting.** `folder_worker.rs:150,538` sorts under defaults. `window_shell.rs:6804–6816,6841–6850` sorts large lists again on the UI thread for custom settings. Pass the effective comparator to both workers.

## Spec

1. **High — interrupted reconciliation.** [Journal stream recovery, line 33](changes/recover-journal-stream-failures/specs/journal-stream-recovery/spec.md#L33) requires that “an incomplete baseline cannot be mistaken for completed coverage”. `ff-indexstore/src/store.rs:1366–1374` clears completion and journal without recording reconciliation intent. `ff-engine/src/volume_session_manager.rs:1063` persists partial recovery cursors. On reconnect, lines 945–961 and 2094–2113 restore an ordinary scan. Line 1194 marks completion without the absence sweep at 1151. Interrupt after a deletion predating journal replacement. Persist intent through sweep and metadata commit, and restart coverage if the seen set is lost.
2. **High — missing directory.** [Directory publication, line 19](changes/bound-directory-snapshot-publishing/specs/directory-publication-budget/spec.md#L19) requires that “each request is satisfied”. `ff-engine/src/ui_server.rs:2005–2033` omits A when A and B each fit separately but B is newer and both exceed the budget together. Retouching A unchanged at 1029–1042 updates recency only. Lines 1589–1603 skip publishing. Track published membership and test A → B → A without content churn.
3. **High — unseen revision acknowledged.** [Directory publication, line 14](changes/bound-directory-snapshot-publishing/specs/directory-publication-budget/spec.md#L14) requires that “the final revision is delivered”. `ui_server.rs:1883–1996` captures candidates. If B arrives before oversized A handling at 2041–2068, assigning `final_ws_rev = ws.revision` absorbs B’s unseen revision. Lines 2103, 2137 and 2156 then certify stale output and suppress reruns. Validate captured revisions before mutating or emitting errors.
4. **Performance — spill compaction.** [Reconciliation resource budget, line 9](changes/bound-reconciliation-memory/specs/reconciliation-resource-budget/spec.md#L9) requires “permit unrelated foreground progress”. `ff-engine/src/index_pipeline.rs:2534,2639–2649,305–320` holds global state during `ff-indexstore/src/reconciliation_seen.rs:311–334,350–411`. After 16 runs, every 15 new runs rewrite the entire prefix, giving quadratic I/O at fixed budget. Stall a merge, issue an unrelated query and count bytes over 46 runs. Use bounded tiered merging outside the lock with generation checks.

**Standards** — 5 findings, most severe is a lost terminal search result. **Spec** — 4 findings, most severe is interrupted recovery being marked complete.
