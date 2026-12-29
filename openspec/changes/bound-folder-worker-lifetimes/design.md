## Context

Static review of `217244d...628b4d1`. Rust paths start at `crates/` and adjacent references use the same module. These are code paths and test hypotheses. No runtime deltas have been measured.

- R4 · High. `ff-ui/src/shell/folder_worker.rs:279–309,324–387` ignores failed spawns for both loaders and the sole filter. Submission still returns a request ID. A worker exit can also leave queued work with no consumer. `search_worker.rs:443–449,550–590` decrements live capacity on normal shutdown but lacks equivalent unwind settlement.

- R5 · High. `window_shell.rs:1213–1229,6744–6774,6832–6850` boxes completions and drops the only result on post failure. ID checks occur on dispatch. Successful posts can retain obsolete full listings until dispatch. A failed current load has no terminal notification.

- R6 · High. `window_shell.rs:5501–5507` waits in `folder_worker.rs:433–455` and `search_worker.rs:525–539`. Calls at `folder_worker.rs:505` and `search_worker.rs:760` can still be inside synchronous directory enumeration. Two stuck calls can consume a pool and a single stuck call can block destruction.

- R7 · Medium. `folder_worker.rs:150,538` sorts under defaults. `window_shell.rs:6804–6816,6841–6850` repeats the sort on the window thread under custom settings. The load completion also hashes each visible name there at `633–671,6775`. This shifts linear and comparison work back into dispatch.

## Goals / Non-Goals

Settle admitted work exactly once and keep navigation and destruction responsive. Preserve pane epochs, source precedence, selection, focus and scroll.

## Decisions

1. Track capacity separately for load, filter and search. Refuse work explicitly when unavailable. On unwind retire capacity, resolve the current job and recover or fail pending requests. A returned ID cannot imply a functioning worker.

2. Use bounded latest-result ownership per pane and job kind. Wake the UI without carrying a complete listing in each message. Guarantee failed-wake recovery and close delivery before teardown. Pair retirement with process-wide admission limits and reap completed workers independently.

3. Pass immutable sort and visibility settings to worker jobs. Compute listing signatures during preparation and validate settings as well as request identity on receipt. Do not resort stale rows.

## Risks / Trade-offs

Unbounded thread replacement trades a hang for retained stacks. Enforce a measured cap and a retryable unavailable state when full. Measure dispatch separately from list display and accessibility work.
