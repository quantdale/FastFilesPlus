## Context

Static comparison at `628b4d1`. Rust references start at `crates/`. SpaceTide references start at `src/Spacetide/Core/` in the [local comparison](../../SPACETIDE-REVIEW.md). Measure each proposed optimization independently before adoption.

- V4 · Per-record allocation. `ff-ntfs-parser/src/mft.rs:289,430–462` selects a name slice then allocates an owned UTF-16 vector for each successful record. `ff-indexsvc/src/volume_scanner.rs:833–875` moves those vectors into a batch and clears it after send. Reusing the outer batch does not reuse individual names.

- V5 · Serialization copies. `volume_scanner.rs:121–133,145–171,182–210,374–401` downgrades by cloning names for legacy peers and builds a second payload around serialized records. `ff-protocol/src/records.rs:582–635` allocates that intermediate. This affects V2 as well as V1 for the payload copy.

- V6 · Receiver allocation. `ff-engine/src/privileged_connection.rs:910–945` calls the owning decoders in `ff-protocol/src/records.rs:357–428`. `ff-engine/src/index_pipeline.rs:2517–2531,7988–8015` converts borrowed records into changes with another name clone. Inspect ownership through callback and retry boundaries before moving buffers.

## Goals / Non-Goals

Reduce allocations per accepted record with bounded storage. Preserve service separation, wire bytes, all parsing checks and contiguous retry semantics. No new raw read backend.

## Decisions

1. SpaceTide `Scanning/NtfsMftScanner.Parsing.cs:151–170,210–250` collects names in worker buffers and reserves output by batch. Compare safe borrowed parsing into a reusable batch arena with moving validated names once. A view cannot outlive record fixup or buffer reuse. Retain owning wrappers where needed.

2. Encode fixed fields and names into a bounded reusable frame in negotiated format. Keep each frame alive through I/O completion. Reject malformed or unencodable records explicitly. Preserve the special intermediate split cursor and last-safe position under failed sends.

3. Compare consuming validated decoded batches with a borrowed frame visitor. No entry or checkpoint may be applied before the entire frame is known valid. Preserve allocation-known differences, UTF-16 units and existing nonservice callers.

## Risks / Trade-offs

Pooled memory can retain a worst-case outlier. Cap retained capacity and test concurrent volumes, oversized names, short and interrupted writes and corrupt final records. Report allocations, bytes copied, CPU and peak live frame bytes by stage.
