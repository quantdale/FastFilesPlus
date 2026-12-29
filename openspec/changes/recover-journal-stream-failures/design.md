## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- J1 · High. `crates/ff-indexsvc/src/usn_journal_reader.rs:409–426,462–469,511–529,686` can end before or after sending JournalOpened. `crates/ff-indexsvc/src/service_connection.rs:431–488` has a specific invalid-resume path but generic exit or panic need not terminate engine state. `crates/ff-engine/src/volume_session_manager.rs:1195–1247,1454–1485` can retain an active stream without a reader.

- J2 · High, restart risk. The service advertises NextUsn at 417–424 while reading from resume_usn at 477. `crates/ff-engine/src/volume_session_manager.rs:1211–1256` persists that tail on first identification or mismatch. A disconnect before backlog or reconciliation completes may skip work. Batch handlers at 1262–1315 update in-memory progress without checking durable position success and need a stale-stream gate.

- J3 · Medium, verify semantics. `crates/ff-indexsvc/src/usn_journal_reader.rs:641–679` sends the last record position for nonempty batches while advancing the reader to a buffer continuation. Replay at an inclusive boundary can duplicate work. A naive switch to the continuation for all chunks could skip unsent records.

- J4 · High. `crates/ff-engine/src/index_pipeline.rs:1685–1701,5205–5228` applies the store batch but suppresses compact invalidation based on basename for non-removals. User files called diagnostics.log or fastfiles.db in unrelated directories can leave clean compact results stale.

## Goals / Non-Goals

Preserve compatible protocols and intentional pause, close and removal semantics. Coordinate with scan retry checkpoints. Exercise simulated streams without operating on live journals.

## Decisions

1. Separate expected cancellation from setup failure, invalid position, read failure and panic. Remove retired registrations and signal loss through a supported path or controlled reconnect. Apply capped retry with one active reader per volume.

2. Separate the advertised high-water mark from the committed resume point. Fence journal changes durably before trusting a new baseline. Serialize acceptance and persistence with stream retirement, reject stale batches, and replay safely on ambiguous writes.

3. Specify the resume convention with chunk tests. Advance only through fully committed data, including filtered batches. Use the buffer continuation only after all preceding chunks are covered.

4. Match managed artifacts by resolved ownership, including parent and volume, and invalidate conservatively on ambiguity. Keep self-generated writes from starting a rebuild loop.

## Risks / Trade-offs

A reconnect can interrupt other volumes → isolate recovery where supported and restore all eligible sessions on connection-wide fallback. Validate crash ordering before optimizing replay.
