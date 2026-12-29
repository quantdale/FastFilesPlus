## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- N1 · High, race. `crates/ff-ui/src/shell/engine_client.rs:523–563` checks session_id while dequeuing, then releases the queue lock before looking up the active pipe. A reconnect at 1155–1174 between those operations can send an old frame to the new peer.

- N2 · High, race. `crates/ff-ui/src/shell/engine_client.rs:456–495,1531–1540` checks the queue generation but still drains all callback maps and acknowledgements after a late write failure. The missing-pipe branch can take any current pipe. A delayed failure from A can reject new B work.

- N3 · High, conditional. `crates/ff-ui/src/shell/engine_client.rs:1690–1710` starts three threads with expect before recording their handles. A later spawn failure can panic after earlier threads have started. Failure paths at 1816–1822 and 1852–1884 invoke callbacks inside a conditional holding a map guard. Reentry into that registry can deadlock.

### Follow-up against `31af704`

The P4 changes add two decode workers at `crates/ff-ui/src/shell/engine_client.rs:1799–1826`. Include all five workers in N3 startup rollback tests.

- N4 · High, race. In the same file at 696–719, a decoder validates its session and installs a mapping, releases the mapping lock, then advances a global announced generation and invokes the callback. Pause after installing A generation 100. Reconnect B at generation 1 (1316–1342), then release A. The late maximum update can suppress B generation 2 at 1374–1389. Two same-session workers can also deliver callbacks in reverse order.
- N5 · Medium, recovery. Admission at 634–651 advances highest_requested_gen. Failed decode at 680–694 logs and continues without clearing eligibility for that generation. A transient failure on the final generation can strand the older view, even if the same generation is offered again. Unchanged requests may skip republication in `crates/ff-engine/src/ui_server.rs:1307–1373,2511–2517`. Distinguish recoverable mapping errors from invalid bytes.

## Goals / Non-Goals

Build on L transport admission limits. Preserve legacy frames and callback semantics. Do not retransmit an ambiguous command automatically.

## Decisions

1. Bind a session object containing pipe ownership and callbacks to admission and dequeue. Serialize publication of a replacement session with retirement. Checking a number again after looking up a mutable global pipe still leaves gaps.

2. Detach only the failed session’s callbacks and invoke them after releasing all locks. Gate admission and registration together, including responses without wire IDs. Roll back partial thread startup and support retry.

3. Make installation and announcement a single session-ordered transition. Deliver through an ordered queue with a lifetime check at consumption. Never invoke external code under the mapping lock. Bound retries of the latest transient failure, supersede them on newer demand and expose a stale or unavailable state if recovery fails.

## Risks / Trade-offs

Old writers can retain a pipe during cancellation → bound retirement and prove all references drain using two controlled pipe endpoints.
