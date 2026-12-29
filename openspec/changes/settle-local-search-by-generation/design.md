## Context

Static review of `217244d...628b4d1`. Rust paths start at `crates/` and adjacent references use the same module. These are code paths and test hypotheses. No runtime deltas have been measured.

- Q5 · High. `ff-ui/src/shell/search_worker.rs:119–145,470–471,822–844` checks cancellation before publication and guards terminal replacement only within the same generation. Pause A after its last check, finish B on the other worker, then resume A. `window_shell.rs:7046–7055` consumes and rejects A after B has been overwritten.

- Q6 · High. `search_worker.rs:143–146,822–844` clears the wake flag on failure and ignores the result. `window_shell.rs:7046–7049` drains on the message alone. A failed final post can leave the pane loading until unrelated activity.

- Q7 · High. `window_shell.rs:275–303,3302–3315,3360–3375,6918–6923` preserves scope on the wire but drops the distinction between folder and subtree on fallback. `search_worker.rs:715–745,771–785` descends from both. The same folder query can gain descendants on disconnect.

- Q8 · High. `search_worker.rs:207–286` hardwires folder grouping and natural comparison. `window_shell.rs:3362–3375,7063–7072` omits those preferences and installs the preselected results. Descending Type ties also differ from `file_list_view.rs:1045–1070`. A final sort cannot recover an excluded winner.

- Q9 · Medium. `search_worker.rs:29–31,621,681–712,747–792` retains a lowercase path for every hit, including losers. The cached pass bypasses the 25,000-entry and 1,400 ms walk checks. The enumerator in `engine_client.rs:2793` also returns a whole directory before polling resumes. This is transient retention and possible deadline overrun.

## Goals / Non-Goals

Preserve independent panes, search syntax and bounded progress. Use existing scope and sort settings across all routes into local fallback.

## Decisions

1. Atomically bind the delivery slot to pane epoch and active generation on submit or clear. Reject obsolete writers inside the slot lock. Recover a failed wake through independent bounded polling or retry with idempotent terminal consumption.

2. Use the resolved scope and a common comparison contract at admission to top K. Keep relevance semantics. Compare against exhaustive sorting under all preferences. Mark unvisited recursive work as limited coverage.

3. Account for cached and live work together. Use bounded enumeration batches, check cancellation between batches and avoid materializing every losing path. Preserve exact deduplication for overlapping inputs or explicitly truncate before exceeding scratch limits.

## Risks / Trade-offs

A blocked native call has no guaranteed wall time. Test the cooperative budget with a fake clock and isolate blocked workers under R6. Reuse only complete searches as future optimization inputs.
