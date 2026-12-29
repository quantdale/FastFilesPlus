## Purpose

Accept only complete compact builds and control rebuild contention.

## ADDED Requirements

### Requirement: Complete compact publication

Only builds covering every eligible source row at a consistent revision SHALL be used for compact search or durable reuse.

#### Scenario: Partial stream

- **WHEN** a later source read fails after earlier rows or volumes succeeded
- **THEN** the prefix is never marked current, saved or served as complete and correct live search remains available

#### Scenario: Capacity limit

- **WHEN** a required volume index or name offset cannot be represented
- **THEN** the build reports a capacity failure without silently dropping data or repeatedly retrying in a tight loop

#### Scenario: Successful retry

- **WHEN** a clean build follows a failed one and the engine restarts
- **THEN** ordered results and membership across all eligible volumes match the authoritative source

### Requirement: Concurrent rebuild progress

Cold rebuilding SHALL allow ordinary queries and unrelated commits to progress during long materialization while preserving generation and memory limits.

#### Scenario: Paused materialization

- **WHEN** a cold build pauses after acquiring its source view and a newer change commits
- **THEN** interactive reads and the commit complete before release and the older build cannot acknowledge the newer change

#### Scenario: Mixed volume sizes

- **WHEN** a large unavailable volume accompanies smaller online volumes
- **THEN** allocation remains within the measured project memory budget and eligible results match the reference build
