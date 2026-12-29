## Context

Static review of `217244d`. The following findings have source evidence and await runtime verification.

- S1 · High. `crates/ff-engine/src/compact_search.rs:780–840,1619–1651,2057–2064` treats Path like Name and compares allocated bytes without knownness. `ff-search/src/search.rs:420–500` orders by folder and places unknown allocations last in both directions. Wrong candidates can be discarded before the final sort (1012–1025).
- S2 · High. Compact relevance uses tier then folded name, ignores descending, and breaks ties by record index. Its byte classifier (1963–1973) merges boundary and substring hits. The reference comparator includes noise, lengths, scope and stable identity. Pipeline 2976–3038 switches paths after mutations. The stress test at 2449–2481 checks success and nonempty results, leaving ordering untested.
- S3 · High. `ff-search/src/query.rs:1595–1599,1677–1718,1790–1852` disables anchor optimization for inline flags but still extracts literals. For `(?x)foo#comment`, comment text can become mandatory. The matcher checks that prefilter (2405–2441) and compact compilation adds it to masks and postings (525–544). Comparing two optimized paths alone can miss this shared error.

## Goals / Non-Goals

Use the existing `ff_search` result comparator and match classification as the ordering contract. Preserve fuzzy membership, query syntax, cold-cache operation and wire limits. Validate regex membership independently with the configured regex engine.

## Decisions

1. Share order semantics across heap admission, cutoff, local selection and merge. Only prune on a proven losing key. Resolve folder data lazily and cache per parent where required. Resorting survivors alone cannot recover lost hits. Use a correct bounded fallback for unsupported optimizations, including pre-open searches.

2. Derive mandatory terms from supported regex syntax or disable narrowing for uncertain constructs across all consumers. Test exact matches against an unfiltered regex including negation and Unicode paths.

3. Compare ordered identities and truncation to an exhaustive match-and-sort oracle. Exercise candidate postings and full ranges on both sides of the 8,192 parallel threshold. Share repeated evaluation logic where doing so preserves hot-loop measurements.

## Risks / Trade-offs

Folder allocation can dominate broad queries → record p50, p95, throughput and temporary memory by sort field. Keep cheap paths for unaffected requests.
