## Context

Static review of `217244d`. The following findings have source evidence and await runtime verification.

- I1 · High. `crates/ff-engine/src/index_pipeline.rs:734–826` releases the state lock at 818, publishes and resets the counter later. A commit at 1445–1451 or 1685–1700 in that gap gets erased. `search_indexed` trusts zero at 2976–3008. A second older builder can also publish last.
- I2 · High. Disabled volumes are omitted at 755–759. Re-enabling the final custom rule clears bypass (1404–1426) without invalidating that incomplete snapshot. An all-locations query can omit the re-enabled volume when another volume still matches.
- I3 · High. `ff-engine/src/main.rs:893–920` captures the cache before stopping producers and ignores rebuild failure. `persist_compact_cache_settled` (pipeline 844–875) can stamp older contents with the final DB stamp. Startup publishes at 658–668 before post-open verification (main 587–645). `ff-indexstore/src/store.rs:960–1005` summarizes counts and metadata, so it cannot independently prove equality of every entry.
- I4 · Medium. Pipeline 828–833 discards save errors. The monitor (main 752–805) updates success times and clears dirty flags even on failure, losing scheduled persistence or retrying every 250 ms on the separate save path.

## Goals / Non-Goals

Keep warmed search off the store mutex. Retain cold streaming, clean-WAL checks, internal-artifact suppression and bounded shutdown.

## Decisions

1. Publish the index with its covered generation under a consistent state-then-index lock order. Compare the captured generation before acknowledging dirty state. Include rule and coverage transitions. Keep disk I/O outside the critical section and prevent an older save replacing a newer one.

2. Quiesce writers before capturing a final eligible snapshot or skip restamping when coverage is uncertain. Keep pre-open acceleration only with proven provenance. Invalidate incompatible old caches through a version or equivalent eligibility gate. A metadata digest alone misses same-count edits.

3. Separate build, publication and durable-save outcomes. Retain disk work independently of pending entries, apply bounded retry delays, and avoid rebuilding just to retry a save.

## Risks / Trade-offs

Additional synchronization can stall queries → measure lock hold time, startup and memory. On incompatible caches rebuild from SQLite without changing user entries. Roll back by ignoring unrecognized cache versions.
