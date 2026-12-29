## Context

Static comparison at `628b4d1`. Rust references start at `crates/`. SpaceTide references start at `src/Spacetide/Core/` in the [local comparison](../../SPACETIDE-REVIEW.md). Measure each proposed optimization independently before adoption.

- U8 · Tiny directory amplification. `ff-ui/src/features/parallel_storage_scanner.rs:423–445,1242–1248,1373–1379,1757–1767` reserves 16 entries and 256 UTF-16 units on first insertion and transfers both vectors into each directory slot. For 100,000 one-entry directories with 12-unit names, the name reservation alone has at least 48,800,000 unused bytes of capacity. Entry slack is additional. This is an allocation model, not measured RSS.

- U9 · Wide traversal queue. `parallel_storage_scanner.rs:1100–1111,1730–1755` forms one extended path vector for every child directory before dispatch. A common deep prefix of L UTF-16 units repeated across C queued children costs roughly 2LC bytes just for those prefixes.

- U10 · Name duplication and limits. `parallel_storage_scanner.rs:885–895,941–966` copies staged names into each tree while directory blocks are still live. `ff-ui-core/src/storage/tree.rs:991–998` can return an empty pair at the arena limit and the caller accepts it. New packing must not turn capacity failure into a nameless entry.

## Goals / Non-Goals

Lower peak memory before and during tree construction. S8–S9 separately address copies after delivery. Preserve long paths, exact UTF-16, cancellation, partial coverage and the unprivileged path.

## Decisions

1. SpaceTide `Scanning/DirectoryScanner.cs:37–39,512–514` separates reusable workspace from reserved result ranges. Compare tight immutable blocks for small directories with batched arenas. Track allocation count and avoid mandatory reallocation when capacity is already useful.

2. Share immutable prefixes and queue child references or bounded chunks. Expand a full path in worker scratch at the last responsible moment. SpaceTide `Scanning/DirectoryScanner.cs:60–81,578–602` also budgets shared parent handles. Prefer path sharing first. Do not assume relative opens preserve namespace behavior on every provider.

3. SpaceTide `TreeBuilder.cs:26–28,155–185` separates narrow and wide names. Compare immutable shared blocks with a lossless one-byte lane plus UTF-16 fallback for entire names. Preserve original code units, including unmatched surrogates, and check every offset. Surface exhausted representation as incomplete or failed. Coordinate name access and tie-breaking with A9 and U11.

## Risks / Trade-offs

More indirection can hurt extraction and rendering. Measure staging capacity, frontier bytes, worker buffers, snapshots and retained readers together. Guard against dangling slices, ownership cycles and output that depends on allocation order.
