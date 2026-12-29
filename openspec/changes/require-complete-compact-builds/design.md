## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- K1 · High. `crates/ff-indexstore/src/compact_index.rs:1373–1386` ignores the stream result, breaks on a volume index overflow and skips a name offset overflow. `crates/ff-indexstore/src/store.rs:1453–1537` can return false after yielding rows. `crates/ff-engine/src/index_pipeline.rs:779–826` can accept a nonempty prefix and clear dirty state. Freshness checks alone cannot detect missing rows at the correct epoch.

- K2 · Performance. `crates/ff-engine/src/index_pipeline.rs:734–818` holds pipeline state across optional checkpoint, digest, source traversal and materialization. Compare `crates/ff-indexstore/src/store.rs:960–1005` with `crates/ff-indexstore/src/compact_index.rs:1329–1356`, where exact per-volume counts are used despite the one-pass description. Measure lock delay and count costs independently.

## Goals / Non-Goals

Preserve the compact memory budget, streaming ingestion, cold startup and the generation checks in guard-compact-index-freshness. Never weaken cache provenance to improve timing.

## Decisions

1. Make completeness a prerequisite to publication. Propagate stream, conversion and representation errors through both builder paths and save scheduling. A nonzero row count proves only that some input was processed. Route failures to the correct live path and retain retry state.

2. Capture consistent source data and a generation. Evaluate a read transaction plus a brief validation and publish section for cold builds. Keep checkpoint and cache stamping synchronized with actual durable state. Avoid copying the full projection just to shorten a lock.

3. Reuse counts from the same snapshot when available. Compare growth overhead and peak memory with the existing exact reservation before replacing it.

## Risks / Trade-offs

Long snapshots can pin the WAL and overload memory → bound readers, retain single-builder admission and measure peak RSS and writer latency together. Treat permanent format limits differently from retryable I/O.
