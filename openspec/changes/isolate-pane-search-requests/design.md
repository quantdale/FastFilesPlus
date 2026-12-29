## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- Q1 · High. `crates/ff-engine/src/ui_server.rs:247–282,314–324,1278–1306` supersedes by client. `crates/ff-ui/src/shell/engine_client.rs:1634–1697` retains callbacks until resolution or cancellation. `crates/ff-ui/src/shell/window_shell.rs:396–397,1835–1855,2270–2281,2335–2340,2445–2453,5645–5666` mixes per-pane IDs with one local generation. Fallback at 5538–5556 reads the active location. Overlapping panes can lose a completion or search the wrong root.

- Q2 · Medium. `crates/ff-ui/src/shell/engine_client.rs:290–301,413,1107–1113` distinguishes privileged mode from persistent coverage. `crates/ff-ui/src/shell/window_shell.rs:887–900,3651–3666,5511,5543–5548` uses the mode flag as coverage. Empty results can cause a redundant local scan in folder-watch mode or imply completeness without coverage.

- Q3 · High. `crates/ff-ui/src/shell/window_shell.rs:2359,2404–2411,2502,5619–5622` submits fixed sort, direction and limit 500 and treats indexed rows as visible. `crates/ff-ui/src/shell/file_list_view.rs:529–605` can only reorder the returned subset. Test a requested largest item ranked 501st in default order and hidden hits occupying the cap.

- Q4 · Performance. `crates/ff-ui/src/shell/window_shell.rs:2445–2453,2530–2550,2586–2648,5639–5666` starts detached local work, has gaps in cancellation during enumeration and can clone cumulative hits on each productive folder after 25 matches. The 25-hit condition bypasses the 120 ms timer for every later increase. Each delivery can trigger another sort and automation refresh. The final comparator also allocates lowercase names per comparison. Compare one cached sort key per hit with the shared comparator under the same Unicode and tie-break rules.

## Goals / Non-Goals

Keep the existing engine supersession rule for older clients. The separate indexed-search change owns comparator and regex parity inside the engine.

## Decisions

1. Capture pane lifetime, scope, query, sort and visibility together. Fairly schedule the latest request per pane through the shared connection, or isolate connections if measured delay demands it. Retire callback ownership on every terminal path.

2. Use scope-specific readiness where proven. Treat unknown coverage explicitly. Do not infer it from elevation or the existence of any indexed volume.

3. Push supported sort and visibility ahead of the cap. Where legacy peers cannot express them, use a compatible complete path or label the limitation. Preserve relevance ordering without an implicit name sort.

4. Use bounded workers and one replaceable progress slot per pane. Check cancellation within large scans, handle failed admission and always deliver the current terminal result.

## Risks / Trade-offs

Serializing panes can delay a second query → exercise fairness under rapid edits and ensure obsolete work releases capacity promptly.
