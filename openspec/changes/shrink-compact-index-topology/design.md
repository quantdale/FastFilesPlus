## Context

Static comparison at `628b4d1`. Rust references start at `crates/`. SpaceTide references start at `src/Spacetide/Core/` in the [local comparison](../../SPACETIDE-REVIEW.md). Measure each proposed optimization independently before adoption.

- K3 · File-proportional directory metadata. `ff-indexstore/src/compact_index.rs:1040–1068,1097–1119,1995–2011,2123–2144` keeps subtree ends for N rows and N+1 child offsets. At 1,000,000 rows this is 8,000,004 bytes of elements before child IDs. Directory-only metadata can be smaller on file-heavy volumes.

- K4 · Build-time overlap. `compact_index.rs:1952–1999,2057–2087,2115–2144` creates temporary and final adjacency arrays in separate phases. In the final phase, counts and write cursors alone occupy another 8N bytes beside offsets and child IDs. Profile each phase separately. The earlier temporary arrays are explicitly dropped.

- K5 · Layout experiment. `compact_index.rs:169–189` fixes records at 72 bytes, including IDs, both size fields and two timestamps. `compact_cache.rs:540–550` serializes that layout and navigation arrays. `compact_search.rs:2690–2809` can reject names before most row fields are needed. Whether a smaller hot row wins depends on memory bandwidth and sort mix.

- K6 · Measurement blind spot. `ff-engine/tests/perf_campaign_bench.rs:234–245` estimates selected vector lengths. It omits subtree ends, pruned keys, exceptional IDs, extension names and spare capacity. At one million rows the missing subtree ends alone represent 4,000,000 bytes. Correct the baseline first and separate logical payload, capacity, live generations and process peak.

## Goals / Non-Goals

Shrink topology and construction scratch first. Treat metadata splitting as a separately gated experiment. Preserve original DFS IDs, arbitrary parent relationships, full-width fields and cache provenance.

## Decisions

1. SpaceTide `CompactArrays.cs:834–899` maps membership bits and cumulative counts to dense directory slots. Evaluate one shared rank map for offsets and subtree ends. For N rows and D directories a candidate uses 16 × ceil(N/64) + 8D + 4 bytes before padding or exceptions. At 10% directories and one million rows that is 1,050,004 bytes. This model excludes child IDs, unchanged data and allocation overhead. Keep dense storage when cheaper.

2. Handle empty children, root, disjoint volumes, orphan chains, cycles and records acting as parents unexpectedly. Provide equivalent accessors or retain the dense representation. Test reusing prefix-sum scratch and deriving counts for actual parents only. Measure construction peaks with a previous generation still live.

3. SpaceTide `CompactArrays.cs:10–15,722–727` uses exceptional storage for uncommon widths. Compare a hot and cold split against the current row before considering packing. Preserve high identity halves, timestamp precision, unknown allocation and extreme values. Keep compatibility via checked conversion or a distinct cache version with safe rebuild. No public wire changes.

## Risks / Trade-offs

Extra indirection or conversion can lose on cache load or random metadata sorts. Measure total private bytes, bytes per row, cache size, rebuild peak and throughput for name, path and metadata queries. Never claim the modeled topology saving for the whole process.
