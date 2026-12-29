## Context

Static comparison at `628b4d1`. Rust references start at `crates/`. SpaceTide references start at `src/Spacetide/Core/` in the [local comparison](../../SPACETIDE-REVIEW.md). Measure each proposed optimization independently before adoption.

- A7 · Whole-population exact map. `ff-ui/src/features/parallel_storage_scanner.rs:997–1005` records every valid file identity. `ff-ui-core/src/storage/tree.rs:1433–1481` reserves the 64-bit table for the full pending length and inserts even singletons. File-heavy trees with no links pay the full cost on each constructed snapshot.

- A8 · Width and overlap. `tree.rs:1434–1446,1467–1481,1526–1533` keeps the pending vector allocation through iteration while a second table grows for nonzero high halves. An all-wide population still reserves the narrow table. Report capacity by width and include pending data in the peak.

- A9 · Repeated tie comparison. `tree.rs:1488–1523,2012–2045` constructs two ancestor chains per duplicate comparison and allocates lowercase strings for non-ASCII segments. Deep link farms can repeat common prefix work. The chosen owner must remain deterministic.

## Goals / Non-Goals

Reduce scratch on ordinary folders while preserving all aliases, volume boundaries, exact versus estimated allocation and stable path choice. Keep the behavior in A4–A6.

## Decisions

1. SpaceTide `Scanning/DirectoryScanner.cs:798–875` uses bounded seen and repeat bitsets as a negative filter. Flag repeats with a deterministic bucket for the complete identity, then revisit all members of flagged buckets including the first. Only a full volume plus low and high ID comparison may group names. Never use a probabilistic answer as proof.

2. Allocate narrow and wide exact state from surviving candidates. When the filter saturates use the exact reference path or an exact bounded alternative. Compare rereading already-published immutable identity blocks with retaining a compact pending list. Do not silently drop identities under memory pressure.

3. SpaceTide `Scanning/DirectoryScanner.cs:897–914` reuses comparison buffers. Reuse chain and fold scratch within a job, bypass identical ancestor portions and preserve FastFiles+ segment and original-unit tie behavior. Release on cancellation.

## Risks / Trade-offs

The extra pass can lose on dense aliases. Benchmark no links, collision-heavy unique IDs, mostly aliases, all-wide and uncertain IDs. Compare every charged path and byte figure to exact grouping in both enumeration orders.
