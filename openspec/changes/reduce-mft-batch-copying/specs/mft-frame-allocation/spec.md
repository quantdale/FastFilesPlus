## Purpose

Reduce allocations and copies across MFT ingestion.

## ADDED Requirements

### Requirement: Bounded MFT serialization

The service SHALL reduce per-record allocations and intermediate copies while emitting equivalent valid V1 and V2 batches within negotiated limits.

#### Scenario: Mixed batch

- **WHEN** a scan contains short and maximum-length names, non-ASCII code units, sparse sizes and root records
- **THEN** serialized bytes, counts, field semantics and resume positions match valid reference frames for each protocol

#### Scenario: Pending I/O

- **WHEN** a frame is split and a later write stalls, fails or is cancelled
- **THEN** buffers remain valid until completion, memory remains bounded and the last safe retry cursor never skips unaccepted records

### Requirement: Checked receiver ownership

The engine SHALL minimize duplicate name allocations while validating the complete incoming frame before applying any record.

#### Scenario: Invalid tail

- **WHEN** an apparently valid batch ends in a malformed final record
- **THEN** the batch causes no partial store mutation, publication or checkpoint advance

#### Scenario: Buffer reuse

- **WHEN** subsequent frames overwrite scratch while the prior batch is retained or retried
- **THEN** accepted names and identities remain exact and scratch returns to the documented retained limit
