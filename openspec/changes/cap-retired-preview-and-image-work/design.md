## Context

Static review of `217244d...628b4d1`. Rust paths start at `crates/` and adjacent references use the same module. These are code paths and test hypotheses. No runtime deltas have been measured.

- H8 · High, retention. `ff-ui/src/features/quick_look_window.rs:825–832` retires each controller. `preview_controller.rs:1313–1334,1344–1368,1535–1557` appends handles to a process-wide deque and joins one at a time. One stalled join keeps later completed handles queued. Reopening can add more workers without a global cap.

- H9 · High, leak path. `preview_controller.rs:1335–1343,1369` sets running before spawning and discards the error. If spawning fails the flag stays true with no consumer. Further retirements accumulate until process exit.

- H10 · High, liveness. `ff-ui/src/shell/thumbnail_cache.rs:1067,1207–1270,1277–1299` and `icon_cache.rs:583–641,794–810` synchronously join extraction workers in Drop. A cancellation flag cannot force a blocked resolver to return. Window destruction can stall even if preview delivery was detached.

- H11 · Medium. `thumbnail_cache.rs:477–505,1081–1085,1117–1132` evicts while the pending map is nonempty, then inserts unconditionally. One measured bitmap larger than the entire byte budget can displace useful entries and still exceed the limit. Test via a tiny configured budget.

## Goals / Non-Goals

Bound worker and handle retention across window lifetimes, keep native ownership explicit and protect the window thread. Preserve existing per-key deduplication and content revisions.

## Decisions

1. Reserve process capacity before starting work. Unregister callbacks before retirement. Reap finished jobs without waiting behind a stalled job and define a safe fallback for reaper startup failure. Bound pending controllers and expose recovery when capacity returns.

2. Retire only worker-owned resources asynchronously. Release UI-bound graphics objects on the correct thread and make stale callbacks harmless even when HWND values are reused. Share lifecycle policy with R6 where practical.

3. Compare measured native bytes with the full budget before evicting other entries. Reject or downsize oversize items, release handles exactly once and suppress repeated extraction loops for the same content and size.

## Risks / Trade-offs

Cancellation remains cooperative. A blocked call may hold resources until return. Test plateau while blocked and actual recovery after release separately, with handle counts independent of internal cache counters.
