## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- B3 · Performance and peak memory. `crates/ff-engine/src/index_pipeline.rs:3103–3118,2515–2530,3184–3264` accumulates a seen set, materializes every existing ID, builds a removal vector and stores committed IDs. Chunked writes only begin after all removals are collected. `crates/ff-indexstore/src/store.rs:1648–1678` returns an owned ID vector. Even an unchanged walk can retain both complete ID populations.

- B4 · Contention and visibility risk. `crates/ff-engine/src/index_pipeline.rs:3163–3284` keeps pipeline state locked over enumeration, rule checks, removal transactions and checkpoint checks. Compact reads at 4254–4295 use independent eligibility checks. Dirty state advances only after the chunk loop, so an intervening compact lookup may still serve a committed removal. Verify the visibility contract with a barrier between chunks.

## Goals / Non-Goals

Extend B1–B2 without reviving redundant writes. Keep coverage evidence for unchanged identities and preserve the distinction between incomplete discovery and failed pruning.

## Decisions

1. Separate bounded discovery from mutation. Compare paged keyset scans and a spillable membership structure against a compact in-memory variant. Require complete enumeration before deletion. Do not trade memory for one durable write per unchanged row without measurement.

2. Fence each chunk by pass, volume configuration and newer mutations. Invalidate compact eligibility no later than the first visible commit and update projection and epochs consistently. Release the writer lock between bounded units while preventing a stale sweep from removing new rows.

## Risks / Trade-offs

Streaming weakens implicit serialization → explicitly fence concurrent edits, preserve failed-prefix accounting and measure temporary storage and WAL growth on two drives.
