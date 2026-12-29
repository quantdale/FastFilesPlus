## Context

Static comparison at `628b4d1`. Rust references start at `crates/`. SpaceTide references start at `src/Spacetide/Core/` in the [local comparison](../../SPACETIDE-REVIEW.md). Measure each proposed optimization independently before adoption.

- M4 · Repeated scope lookup. `ff-engine/src/compact_search.rs:1795–1803` resolves the path on every scoped request. `ff-indexstore/src/compact_index.rs:1124–1158` folds every segment and walks children, including files, until a directory matches. A late or absent child under a wide parent repeats that work per keystroke.

- M5 · Global work for local hits. `compact_search.rs:2054–2108,2121–2187` knows the recursive DFS interval before lookup but restricts results after global lookup. `compact_index.rs:864–928,988–1021` can first union exceptional rows, intersect global postings or concatenate and sort extensions. An owned result may then be copied to narrow it. The direct-child fast path already borrows the correct slice.

- M6 · Candidate limits arrive late. `compact_index.rs:898–926` can construct large intersections or unions before testing the cap. `compact_search.rs:36–37,1860–1868,2248–2270` limits final choices and polls in evaluation, while these earlier merge loops lack a cancellation input. A rejected candidate set can cost both materialization and a scan.

## Goals / Non-Goals

Reduce scope resolution, allocation and cancellation cost without changing query meaning. Keep existing fast paths on small directories and unscoped workloads.

## Decisions

1. SpaceTide `FileTree.cs:2015–2024` and `FileTree.Lookup.cs:8–64` charge repeated scans before indexing children, invalidate on version change and retain linear first-match behavior. Test a byte-capped directory-only lookup or a small resolved-scope cache tied to the exact immutable index. Bound bookkeeping for one-shot misses too.

2. Use the proven half-open descendant interval to bisect each sorted posting, including exceptional folds, before choosing a candidate plan. For multi-extension unions compare bounded ordered merging with scanning the local slice. Do not infer emptiness from a pruned or unusable term. SpaceTide `NameSearch.cs:336–344` chooses the scoped population up front. FastFiles+ can also exploit its sorted postings.

3. Use a shared per-request scratch limit and cancellation checkpoints during planning. Switch to a complete scoped scan on cost overflow. Distinguish cancellation, empty and fallback outcomes. Avoid copying a narrowed owned vector when a slice or in-place range suffices.

## Risks / Trade-offs

Extra indexing can penalize one-shot paths. Measure siblings visited, posting elements touched, peak capacity, cancellation work and p95 over repeated and cold scopes. Never broaden an unresolved folder to the entire drive.
