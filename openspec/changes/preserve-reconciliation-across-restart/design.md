## Context

Static review of `217244d...628b4d1`. Rust paths start at `crates/` and adjacent references use the same module. These are code paths and test hypotheses. No runtime deltas have been measured.

- J5 · High. `ff-indexstore/src/store.rs:1366–1374` invalidates progress without a durable reconciliation marker. `ff-engine/src/volume_session_manager.rs:945–961,1063,2094–2113` can save and resume a partial cursor with ordinary scan state. After reconnect, the ordinary branch at `1194` can mark completion without the absence pass at `1150–1158`. A pre-gap deletion may survive recovery.

- B5 · High latency risk. `ff-engine/src/index_pipeline.rs:305–320,2533–2535,2635–2650` records seen IDs under the shared state lock. This can enter sorting, filesystem I/O and full merges in `ff-indexstore/src/reconciliation_seen.rs:311–334,350–411`. A slow scratch volume can stall unrelated readers.

- B6 · Medium, scaling. `reconciliation_seen.rs:22,326–334,350–411` compacts all runs at 16 into one. With distinct fixed-size runs this rewrites prefixes of 16, 31, 46 and so on, giving quadratic cumulative merge traffic in the number of runs. The RAM cap alone does not bound total I/O.

## Goals / Non-Goals

Make recovery restartable and keep interactive work independent of spill latency. Retain the SQLite owner, existing incremental protocol and ordinary first-scan resume behavior.

## Decisions

1. Persist reconciliation intent at invalidation and clear it only with successful durable completion after the sweep. On lost seen evidence restart full coverage for the affected volume. Treat ambiguous legacy incomplete volumes conservatively. Preserve genuine first-scan checkpoints.

2. Give scratch a per-session owner. Reserve work under lock, process outside the shared lock, then revalidate volume, attempt, rules and ordering before accepting evidence. Wait for all admitted work before any removal. Failed or superseded work cannot authorize deletion.

3. Use bounded fan-in levels or equivalent external merging. Track resident and scratch high water, cumulative bytes, open readers and lock waits. Compare increasing run counts to an exact in-memory oracle.

## Risks / Trade-offs

Restarting from zero costs time. A missing or stale spill is insufficient evidence for deletion. Include migration, scratch exhaustion, interruption and volume replacement in tests.
