## Context

Static comparison at `628b4d1`. Rust references start at `crates/`. SpaceTide references start at `src/Spacetide/Core/` in the [local comparison](../../SPACETIDE-REVIEW.md). Measure each proposed optimization independently before adoption.

- M7 · Folder order can retain paths for losing candidates. `ff-engine/src/compact_search.rs:1263–1278,1428–1478,2255–2262,2667–2669` resolves a full path for the comparison prefix and stores it per worker. `ff-indexstore/src/compact_index.rs:1196–1276` also memoizes and clones ancestor strings. In a deep chain the sum of stored prefix lengths can grow quadratically with depth up to the existing guard.

- M8 · Predicate allocation. `compact_search.rs:3099–3180` already prechecks compatible names. On the remaining path it resolves an owned folder and copies the name into a Candidate for each survivor. Many siblings can repeat the same parent-only test. Some branches depend on the whole item and cannot share a boolean.

- M9 · Repeated expression evaluation. `compact_search.rs:2372–2389,2919–2938` isolates regex instances per worker but re-evaluates surviving names per row. Repeated build trees may have many byte-identical basenames. This is separate from caching whole results across queries.

## Goals / Non-Goals

Bound auxiliary memory for broad path order and expensive predicates. Preserve FastFiles+ ordinal comparison, relevance, OR and negation. Introduce no persistent query cache.

## Decisions

1. SpaceTide `NameSearch.Ordering.cs:370–425` uses reusable path scratch to screen folders against a cutoff. Compare using FastFiles+ ordering and retain only budgeted winner or hot-parent metadata. Reject a whole parent only on a strict, monotonic loss. Equal paths still need name and identity ties. Account for fast metrics and ancestor memoization across workers.

2. Borrow existing names and paths where supported. Cache only proven parent-invariant subexpressions, scoped to a query, parent and volume. A path containing the basename, mixed OR or unsupported fold must retain canonical evaluation. Compare with simply reusing the last parent buffer.

3. SpaceTide `NameSearch.Matching.cs:138–169,178–208` samples recurrence and checks exact name equality on a cache probe. Test a bounded worker-local table of representative record IDs and name-only match outcomes. Store completed results only. Keep row metadata, eligibility and rank outside. Skip cheap literal paths, unprofitable samples and exhausted budgets.

## Risks / Trade-offs

Path churn can trade memory for reconstruction time. Test reverse order, common prefixes, many distinct parents, deep Unicode paths and repeated versus unique names. Keep the existing matcher when the sample adds more work than it saves.
