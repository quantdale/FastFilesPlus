## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- L1 · High under stalled reads. `crates/ff-engine/src/ui_server.rs:103–121,1476–1527` has no explicit byte cap on discrete frames, prioritizes them over pending state and breaks the writer on failure. The independent reader at 808–843 can continue admitting work.

- L2 · Medium. `crates/ff-engine/src/ui_server.rs:781–805` discards spawn outcomes with registration around startup. Reader join handles accumulate until shutdown at 626. Check lost worker and reconnect loops for retained clients and handles.

- L3 · High for responsiveness. `crates/ff-ui/src/shell/engine_client.rs:150,329–360,1539,1624–1697` serializes writes with a five-second deadline. UI submissions can wait for the transport and a shutdown event lock can delay interruption. A failed write also leaves uncertainty about frame delivery.

## Goals / Non-Goals

Keep framing, request ownership, ordered replies and legacy peers. A single unhealthy client must not stall other connections.

## Decisions

1. Budget outbound frames and bytes per client, including the active write. Fairly interleave the latest replaceable status and generation with ordered discrete replies. Disconnect an overloaded peer explicitly if a required reply cannot be retained.

2. Make startup rollback and teardown idempotent across both workers. Cancel blocked I/O on either failure, unregister once, release pending jobs and reap completed threads during normal operation. Avoid joining under shared locks.

3. Queue writes off the window thread with finite admission. Let shutdown signal independently of the write lock. Retire a session on ambiguous partial writes and settle each callback once. Blind retries risk duplicate commands.

## Risks / Trade-offs

An overly small budget disconnects healthy bursts → size against maximum legal frames and measured bursts, then test concurrent healthy and stalled peers.
