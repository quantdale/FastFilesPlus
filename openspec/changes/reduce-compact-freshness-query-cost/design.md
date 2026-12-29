## Context

Static comparison at `628b4d1`. Rust references start at `crates/`. SpaceTide references start at `src/Spacetide/Core/` in the [local comparison](../../SPACETIDE-REVIEW.md). Measure each proposed optimization independently before adoption.

- I5 · Population work. `ff-indexstore/src/store.rs:1862–1906` runs a grouped entry count whenever the freshness digest is requested, even through the digest-only wrapper at `1040–1045`. `ff-engine/src/index_pipeline.rs:1577–1607` obtains it before streaming entries on the same snapshot. `compact_index.rs:1671–1688` uses counts to size extraction. Measure index-page visits as well as row extraction.

- I6 · Blocking verification. `index_pipeline.rs:1165–1178,1195–1208,1224–1237,1429–1434,1717–1753` includes synchronous digest checks on load, verification, the projection branch and shutdown. Several hold engine state. The same unchanged population can be counted repeatedly. The cold read-session path already releases shared state for expensive work.

- I7 · Incomplete evidence. `store.rs:1871–1924` substitutes zero on several errors, stops grouped iteration on error and still returns a nonzero value. `read_session.rs:293–308` wraps that result. A partial observation is indistinguishable from a successful evidence read at this interface. This is a correctness prerequisite for any reuse.

## Goals / Non-Goals

Reduce work per unchanged generation and protect foreground progress. Keep the open store authoritative. Never relax I1–I4, K1–K2 or J5 coverage checks.

## Decisions

1. Separate an unavailable proof from a valid empty store. Propagate preparation, iteration and field failures. Distinguish sizing hints from authoritative evidence. Reject reuse on uncertainty even if the file stamp matches.

2. SpaceTide `ScanCache.Sources.cs:54–77,90–121` binds saved counts to a validated source. In Rust, first test reuse of a successful count within a pinned read snapshot. Compare with recomputing exact per-volume counts during an already-required complete walk or maintaining transactionally updated totals. Filtered extraction cannot stand in for whole-store coverage.

3. Prefer the smallest proven design. Reuse only with matching store incarnation, revision, volume state and all existing evidence. Recheck after leaving the shared lock. If using durable counts, cover migrations, rollback, deletion, repair, same-count edits and unsupported writers. Retain full validation for ambiguous cases.

## Risks / Trade-offs

A cached count alone proves neither content nor freshness. Record query plans, visited rows or index steps, lock duration, WAL growth, startup and shutdown p95, and write cost. Reject a shortcut that merely moves an equivalent scan to each commit.
