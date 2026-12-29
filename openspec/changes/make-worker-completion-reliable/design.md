## Context

Static review of `217244d`. The following findings have source evidence and await runtime verification.

- W1 · High. `crates/ff-engine/src/compact_search.rs:62–132,151–195` counts requested worker IDs even when spawn fails. A missing worker never decrements remaining. Worker panic skips the decrement at 116. Caller panic at 174 bypasses waiting and clearing the borrowed callback. The scoped fallback ignores join errors at 210–219.
- W2 · High. `crates/ff-ui/src/features/parallel_storage_scanner.rs:241–265,302–349` reserves thread counts before spawning, ignores failure and signals completion only after normal return. With no successful spawn, async work stays queued. A lost job can block both completion waits (1206, 1320–1333) and UI joins (1244–1267).

## Goals / Non-Goals

Guarantee progress under startup failure and unwinding for both pools. Keep engine and UI independent. Exclude changes to ranking and tree layout.

## Decisions

1. Use a bounded executor with safe scoped borrowing for search, including caller work. Eliminate manually reconstructed stack callbacks where possible. Select a serial fallback when capacity is unavailable. Never return from a scope until admitted readers have released borrowed state. Replacing only the counter would leave lifetime and panic handling unresolved.

2. Track actual scanner capacity and job ownership. Recover spawn failures before waiting, using caller execution or explicit failure when there is no consumer. On worker failure mark the session failed, wake peers, settle queued obligations and repair capacity. Keep task counts and job counts distinct. Handle coordinator creation failure too.

3. Use deterministic injection at dispatch, worker and caller boundaries. A timeout is a test guard, never permission to return while borrowed work remains.

## Risks / Trade-offs

Fresh threads per request can hurt tail latency → compare warm and concurrent runs, bound oversubscription and retain buffer reuse. A failed partition must never appear as a complete result.
