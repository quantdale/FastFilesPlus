## Context

Static review of `217244d`. The following findings have source evidence and await runtime verification.

- V1 · High. `crates/ff-engine/src/volume_session_manager.rs:949–1044` marks a failed batch but accepts later frames and updates both cursors. After A succeeds, B fails and C succeeds, 1064–1083 schedules a retry using C at 1430–1449. `ff-indexsvc/src/volume_scanner.rs:1069–1072,1123–1126` consumes that cursor, potentially skipping B.
- V2 · High. Session success and journal activation are prepared at 1085–1106 before the unchecked completion write at 1123–1125. At 1126–1137 the reconciliation time advances even when `ff-engine/src/index_pipeline.rs:2007–2102` exits early or only some removal chunks commit.
- V3 · Conditional. The service splitter at `ff-indexsvc/src/volume_scanner.rs:319–360` forwards the same next reference on intermediate and final frames. Normal producers already pre-limit batches (860–875,1270–1299). Verify reachability and guard the split path against future premature acknowledgement.

## Goals / Non-Goals

Keep negotiated V1/V2 records, legacy peers without attempt-start frames and the existing retry scheduler. Avoid changes to on-wire framing or service privileges.

## Decisions

1. Share post-decode state transitions for both record versions. Latch the first apply or checkpoint failure, freeze at the last durable prefix, and drain later frames until the attempt boundary. Only promote a cursor after the corresponding commit. Replay from an earlier safe point when in doubt.

2. Make completion and reconciliation outcomes explicit. Perform store work outside the session lock and revalidate attempt identity before activation. Gate timestamps and journal commands on success. Rebuild reconciliation coverage after a partial pass so untouched entries survive.

3. With split delivery, only the final subframe may advance past the whole batch. Retain the preceding safe position for intermediate chunks. Verify this with simulated disconnects and the existing frame limits.

## Risks / Trade-offs

Replays increase duplicate work → prove upserts are idempotent and exercise restart against a temporary database. Do not require a live privileged service for regression tests.
