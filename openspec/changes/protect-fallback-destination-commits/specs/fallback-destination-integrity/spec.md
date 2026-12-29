## Purpose

Protect prior destinations and all file data during long-path transfers.

## ADDED Requirements

### Requirement: Safe destination publication

A fallback replacement SHALL preserve the approved destination until the entire replacement can be committed and SHALL leave unrelated files untouched.

#### Scenario: Failure mid-copy

- **WHEN** a replacement of a read-only sentinel is cancelled or runs out of space after a partial write
- **THEN** the sentinel retains its contents and attributes and the failure identifies any owned staging residue

#### Scenario: Conflicting destination

- **WHEN** the approved target changes before publication
- **THEN** the operation preserves the new occupant and reports a conflict without deleting its source

### Requirement: Complete move payload

Cross-volume source removal SHALL require evidence that all file data reached the intended destination and remains protected through removal.

#### Scenario: Named data

- **WHEN** a file with empty primary content and nonempty named data moves to a destination that cannot preserve the named data
- **THEN** the original remains intact and the operation reports the unsupported payload

#### Scenario: Destination drift

- **WHEN** an earlier published sibling is removed or modified before cleanup
- **THEN** the corresponding source remains and the changed destination is never used as proof of transfer

#### Scenario: Successful transfer

- **WHEN** a supported multi-stream file completes transfer
- **THEN** all streams match the source and only verified moves remove originals
