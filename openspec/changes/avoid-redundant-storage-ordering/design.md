## Context

Static comparison at `628b4d1`. Rust references start at `crates/`. SpaceTide references start at `src/Spacetide/Core/` in the [local comparison](../../SPACETIDE-REVIEW.md). Measure each proposed optimization independently before adoption.

- U11 · Wide sibling movement. `ff-ui-core/src/storage/tree.rs:105–131,1667–1726` sorts 64-byte nodes for each nontrivial child range, then repairs grandchildren after moving directories. Cancellation is checked between directory iterations, not within a single large comparison sort. This can dominate cancellation latency in a flat tree.

- U12 · Overlapping leaderboard work. `tree.rs:1784–1803,1894–1925,1980–1982` builds three heaps during rollup. `ff-ui-core/src/storage/ranking.rs:853–860,889–945` walks every node again for an unfiltered request. `ff-ui/src/features/storage_analysis_view.rs:41,862–869` requests 200 rows. The tree keeps 500 files and 200 folders and recent files. Different eligibility or tie rules make blind reuse unsafe.

- U13 · Expensive small revisions. `ff-ui/src/features/parallel_storage_scanner.rs:881–915,1035–1041,2173–2210,2238` skips unchanged snapshots and starts cadence from completion. A single new directory after each interval can still trigger a full rebuild of all reachable data while a large scan trickles to completion. This extends U1–U3 beyond unchanged revisions.

## Goals / Non-Goals

Reduce cumulative snapshot CPU and time to useful results while preserving interaction, exact final ranking, terminal delivery and coverage. Avoid a second long-lived order for every tree unless measured.

## Decisions

1. SpaceTide `FileTree.cs:2137–2159,2235–2255` moves child IDs, exploits already ordered keys and skips invariant bits. Benchmark ordered-range checks, narrow index permutations or cancellable chunked sorting. Preserve the full FastFiles+ comparator including secondary logical size, directory priority and tie keys. Publish only complete permutations and verify child and parent links.

2. Produce a compatible ranking snapshot once, or avoid computing legacy heaps in consumers that do not use them. Require an exact eligibility, metric, rules, cutoff, tie and limit match. Retain exhaustive filtered ranking. SpaceTide `CompactArrays.cs:985–988` illustrates retaining only needed derived values. FastFiles+ must verify its own ranking semantics.

3. Track changed work and prior build cost. Coalesce small deltas within a bounded preview-age policy, keeping progress counters, first useful preview, explicit cancellation and final build independent. Consider directory-level reuse only after showing a remaining bottleneck. SpaceTide `FileTree.cs:762–765` uses level independence for totals. Measure before adding parallelism to an already busy scanner.

## Risks / Trade-offs

Extra scratch, reordered IDs or excessive deferral can hurt responsiveness. Compare full reference order, parent traversal, selected paths, treemap hit tests and rankings. Record time to first preview, maximum preview age, cumulative node visits, cancellation work and final latency.
