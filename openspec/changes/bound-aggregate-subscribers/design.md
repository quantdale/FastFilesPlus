## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- Y1 · High, race. `crates/ff-engine/src/ui_server.rs:591–625` removes the last waiter without detaching the active key. Pause after the worker chooses no result at 2378–2419. A new caller can join at 556–563 before finish_job takes its waiter. Lines 2421–2434 skip every reply when the template is absent.

- Y2 · High, race. `crates/ff-engine/src/ui_server.rs:543–570,2381–2385` groups solely by volume and parent. A subscriber arriving after a subtree commit can join an older read transaction and inherit its obsolete totals.

- Y3 · Resource growth. `crates/ff-engine/src/ui_server.rs:556–586` caps distinct queued keys at 32 after both waiter append paths. A single stalled key can accumulate unlimited waiters and matching client callbacks (`crates/ff-ui/src/shell/engine_client.rs:1798–1823`). Completing them together can overflow the bounded reply transport.

## Goals / Non-Goals

Keep coalescing for compatible reads. G owns presentation and units. This proposal covers admission, cancellation and settlement after a traversal has started.

## Decisions

1. Close a job to admission before its cancellation decision is visible. Bind waiters to a read revision or queue a successor if current coverage is not proven. Avoid using path alone to distinguish generations.

2. Cap waiters per client, key and coordinator, including active work. Reject excess demand explicitly and retire obsolete client callbacks. Bound fan-out in coordination with L and N.

## Risks / Trade-offs

Rapid updates can defeat sharing → merge compatible successor requests and test eventual delivery once commits stop.
