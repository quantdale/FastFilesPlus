## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- B1 · High. `crates/ff-engine/src/background_crawler.rs:270–326,381–405,667–747` seeds and upserts rows then marks completion. `crates/ff-engine/src/index_pipeline.rs:1939–1946` records completion without comparing missing identities. A file deleted between complete folder-mode walks can remain searchable when no other source supplies a removal.

- B2 · Performance. The crawler revisits drives after cooldown (`crates/ff-engine/src/background_crawler.rs:44,446–449`). `crates/ff-indexstore/src/store.rs:2363–2475,1996–2104` issues conflict updates and candidate maintenance for repeated named rows. `crates/ff-engine/src/index_pipeline.rs:1437–1452,2986–2988` counts attempted changes against compact eligibility. A logically unchanged walk can trigger term updates and another full build.

## Goals / Non-Goals

Reconcile index records only. Preserve files, partial field masks, crawler identity guarantees and recovery on interruption. Require confirmed coverage from verify-background-crawl-completion.

## Decisions

1. Track observed identities independently of mutation counts across all crawl phases. Compare against a generation-fenced starting set only for scopes proven complete. Reuse existing reconciliation support where its ownership and failure semantics match. Never infer a deletion from an unreadable child.

2. Within a transaction compare the effective masked values, including unknown versus zero allocation. Distinguish insert, rename, metadata change and unchanged. Maintain terms for name changes or repair, and advance consumers only for relevant committed changes.

3. Keep reconciliation and candidate repair explicit even if unchanged upserts stop rewriting terms. A per-row pre-read could erase the savings, so compare conditional writes and batched alternatives.

## Risks / Trade-offs

A stale sweep could remove concurrent inserts → reject obsolete passes, guard each removed identity against a newer mutation and retry after rollback. Bound tracking storage for large drives.
