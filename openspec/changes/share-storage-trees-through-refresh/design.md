## Context

Static review of `217244d...628b4d1`. Rust paths start at `crates/` and adjacent references use the same module. These are code paths and test hypotheses. No runtime deltas have been measured.

- S8 · High, memory and latency. `ff-ui/src/shell/window_shell.rs:2182–2197,2614–2630,2655–2670` normally shares one tree, then can mark cache and both views separately. `ff-ui-core/src/storage/mod.rs:102–107`, `ff-ui/src/features/disk_map_view.rs:760–766` and `storage_analysis_view.rs:655–669` each deep-clone it. `ff-ui-core/src/storage/tree.rs:748–766` owns node, name and summary vectors. One cancellation can produce three separate copies and trigger ranking again.

- S9 · High, latency. `window_shell.rs:2601–2613,4367–4373` reclassifies stale deliveries and committed settings inline. `storage/mod.rs:111–120` clones every cached tree and `disk_map_view.rs:503–520` repeats the work for its copy. `storage/tree.rs:1253–1288` walks the nodes. Off-thread ranking does not remove these separate UI passes.

- S10 · High, liveness. `storage_analysis_view.rs:830–909,979–1024` converts spawn failure to None, then records the pending request anyway. A repeated key returns early. A panicked thread can also leave a stored handle without a live worker. Rows were already cleared.

## Goals / Non-Goals

Share heavy data across cache and views while keeping coverage, colors, labels, totals and hit testing consistent. Preserve category edits without another filesystem walk.

## Decisions

1. Represent coverage separately from immutable bulk data, or use a shared shallow revision. Apply a terminal transition once for the matching scope and scan. Reuse valid rankings when only status changes.

2. Compute derived classification once per unique tree and rules revision outside dispatch. Keep bulk arrays shared. Coalesce superseded jobs, lazily update cold cache entries and reject obsolete results before any consumer sees them.

3. Publish pending only after admission. Bind success and failure to the exact ranking key. Clear dead worker state, surface retry and avoid restarting on every paint.

## Risks / Trade-offs

An off-thread deep copy can still double memory. Measure distinct payloads and peak private bytes, including old generations held by consumers. Keep safe-core restrictions and avoid adopting native page mapping solely for status updates.
