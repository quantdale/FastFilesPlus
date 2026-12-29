## Purpose

Give folder-watch indexing reliable progress and stable directory relationships across repeated walks.

## ADDED Requirements

### Requirement: Committed coverage
A background drive scan SHALL claim complete coverage only after required reads, batch writes and the completion record succeed.

#### Scenario: Shallow write fails
- **WHEN** a shallow pass loses a batch before the deep pass reaches that directory
- **THEN** the deep pass or a scheduled retry replays missing entries and no false completion is published

#### Scenario: Last write fails
- **WHEN** the final batch or completion marker cannot be saved
- **THEN** the drive stays retryable without waiting for the normal completed-drive interval

#### Scenario: Directory read interruption
- **WHEN** opening the root fails or an included directory returns a read error after one page
- **THEN** the scan reports failed or partial coverage, retains committed rows and distinguishes normal end and configured exclusions

#### Scenario: Paused scan
- **WHEN** settings change or the user pauses while rows are buffered
- **THEN** interrupted work cannot mark that drive complete and resumed traversal reaches descendants beyond the shallow limit

### Requirement: Stable identities
Entries that lack a directly representable identity SHALL remain distinct across passes or be explicitly reported as unresolved.

#### Scenario: Overlapping traversals
- **WHEN** profile and root walks encounter different wide or zero IDs and a refresh visits them in reversed order
- **THEN** no unrelated entry is overwritten, resolved children retain their correct parents and unresolved coverage is marked partial
