## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- M1 · Performance and peak memory. `crates/ff-engine/src/index_pipeline.rs:5483–5538` labels the cold path streaming, but the visitor clones every admitted EntryRecord including its name before evaluation. With no ASCII prefilter a small result limit still permits a volume-sized temporary collection. Candidate staging at `crates/ff-indexstore/src/read_session.rs:308–311,409–491` can add another copy.

- M2 · Performance. `crates/ff-engine/src/index_pipeline.rs:5587–5619,6842–6887` rereads the candidate and each ancestor separately via `crates/ff-indexstore/src/read_session.rs:538–564`. Sibling hits repeat the same path work. Cycles can cost up to 4096 probes per materialization. Compare with the visited set at 715–745.

- M3 · Race affecting latency. `crates/ff-engine/src/compact_search.rs:2151–2218` polls the external cancellation source only in partition zero. Other workers read a local flag. When zero finishes first, later cancellation can go unobserved by remaining partitions until join, including serial fallback at 457–491.

## Goals / Non-Goals

Keep the authoritative query semantics of S. Bound scratch independently of total candidate count. Read a single consistent revision and preserve the candidate fallback contract.

## Decisions

1. Use a bounded, resumable cursor or batches with stable continuation and snapshot identity. Keep staged FTS failure atomic and avoid partial delivery followed by duplicate canonical replay. Do not use offset pagination over a moving dataset.

2. Reuse bounded ancestor resolutions keyed by volume, full identity and read revision. Detect cycles promptly. Keep query ranking, filters and path materialization consistent when a parent is unavailable.

3. Expose cancellation to every partition through a thread-safe token or caller polling while waiting. Avoid a mutex acquisition per candidate. Keep W’s unwind and borrowed-input guarantees.

## Risks / Trade-offs

Additional readers can pin the WAL → measure statement count, peak live records, cancellation lag and read-view lifetime alongside RSS.
