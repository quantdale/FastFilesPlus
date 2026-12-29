## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- D1 · High. `crates/ff-engine/src/ui_server.rs:1047–1066,1117–1144` caches indexed requests without a local watch. `publish_snapshot:647–701` overlays those rows by path after fresh shallow export. A cached shallow listing can win over a rename, while deeper paths have no automatic refresh in this loop.

- D2 · High. `crates/ff-engine/src/ui_server.rs:1164–1218` changes status but retains entries on a failed watch enumeration, or skips the update after overflow. Contrast explicit failure at 1067–1108 and `crates/ff-engine/tests/r5_regressions.rs:826`. `crates/ff-ui/src/shell/window_shell.rs:2244–2264` can still materialize those rows.

- D3 · Medium, race. `crates/ff-engine/src/ui_server.rs:1110–1141,1222–1257` checks the epoch during insertion and registers the watch later. Release between those operations can leave a late registration. `crates/ff-engine/src/directory_watcher.rs:44,365–376,431–448` limits native watches to 32 versus 1024 degraded entries in `crates/ff-engine/src/ui_server.rs:74`. Test re-registration and eviction before assuming continued live coverage.

## Goals / Non-Goals

Preserve indexed and fallback paths. Do not introduce a watch per indexed directory or force a full-volume refresh per commit.

## Decisions

1. Track source version and availability per retained path. Refresh affected requested paths before export or invalidate them explicitly. Simply reversing merge order misses deep paths and removals.

2. Publish a terminal error with no actionable stale rows on failed refresh, including overflow. Preserve the reason and allow bounded recovery.

3. Assign a registration token per path and source. Recheck after registration, discard old callbacks, and unwind handles outside working-set locks. Signal eviction or arrange revalidation so cache capacity cannot imply watch coverage.

## Risks / Trade-offs

Rapid changes can starve refreshes → merge invalidations and guarantee a final refresh after quiescence. Avoid letting an unrelated release cancel current work.
