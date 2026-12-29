## Purpose

Prevent resumed MFT indexing from skipping uncommitted records or claiming incomplete reconciliation.

## ADDED Requirements

### Requirement: Contiguous scan progress
Resume state SHALL never advance beyond an uncommitted gap within a scan attempt, including across disconnection and process restart.

#### Scenario: Middle batch fails
- **WHEN** A commits, B fails and C arrives before the terminal frame on either record version
- **THEN** retry begins at or before the end of A, replay restores all three batches and there are no duplicate entries

#### Scenario: Cursor write fails
- **WHEN** a batch is durable but its cursor update fails
- **THEN** restart uses the last durable safe position and replay leaves the correct entry set

#### Scenario: Split delivery
- **WHEN** delivery is interrupted between two frames representing a single logical batch
- **THEN** resumption covers every record from the undelivered suffix

### Requirement: Durable terminal status
A session SHALL acknowledge scan and reconciliation success only after the corresponding durable operations succeed.

#### Scenario: Completion write refused
- **WHEN** the store rejects the final completion marker
- **THEN** the session schedules recovery without publishing success or opening a new journal on that basis

#### Scenario: Partial reconciliation
- **WHEN** enumeration fails or one of several removal chunks fails
- **THEN** the last successful reconciliation time remains unchanged, pending work is recoverable and the next complete pass converges
