## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- P1 · Performance. `crates/ff-engine/src/ui_server.rs:353–391,647–710,1146–1161` advances revision on touches and asks for counted volume metadata. `crates/ff-engine/src/index_pipeline.rs:1383–1385` and `crates/ff-indexstore/src/store.rs:1214–1241,1582–1592` put per-volume counts on a path that only needs metadata. Repeated requests can re-export and encode unchanged listings.

- P2 · High, race. `crates/ff-engine/src/ui_server.rs:647–701` releases the signature check before assembly. `crates/ff-engine/src/snapshot_publisher.rs:190–237` serializes final publication only. Delay an older export until a newer export wins to test whether older data gets the higher generation.

- P3 · High at capacity. `crates/ff-engine/src/ui_server.rs:661–669` floors the per-volume allowance at 128, allowing 640 directories on five populated volumes against a 512 target. Directory count cannot guarantee the 256 MiB ceiling (`crates/ff-protocol/src/snapshot_format.rs:6`). Zero from the publisher gets no recovery at 697–701. Four older mappings can also be retained (`crates/ff-engine/src/snapshot_publisher.rs:31,202–229`).

- P4 · Performance. `crates/ff-ui/src/shell/engine_client.rs:363–412` invalidates the parsed cache. The next reader can parse a full owning map under the view lock via `crates/ff-ui-win32/src/shared_snapshot_view.rs:207` and `crates/ff-protocol/src/snapshot_format.rs:718`, even when only one directory is needed.

## Goals / Non-Goals

Keep immutable mappings and compatible reader lifetime guarantees. This change covers directory snapshots only.

## Decisions

1. Separate recency from content revision and use the existing metadata-only path. Preserve completion for a repeated request even when no bytes change.

2. Use a single publisher with a coalesced pending revision and recheck inputs before commit. Locking the whole export would block request admission.

3. Budget exact encoded sizes before allocation. Reserve demand first, distribute spare space globally across volumes, then reduce optional content on failure. Surface an oversized directory explicitly without silently shortening it.

4. Decode once off the foreground path into a shared generation, or use validated lazy lookup if measurements favor it. Never install a stale decode. Keep the mapping alive throughout access.

## Risks / Trade-offs

Concurrent decoding can raise peak memory → cap in-flight generations, measure active and retired mappings together and keep recovery bounded.
