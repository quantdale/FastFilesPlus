## Purpose

Keep open folder listings consistent with their current source.

## ADDED Requirements

### Requirement: Authoritative requested directories

A published requested listing SHALL reflect its claimed source revision and expose failures without stale actionable rows.

#### Scenario: Indexed rename

- **WHEN** a cached shallow directory and a deep requested directory change without another explicit request
- **THEN** the next generation covering those changes shows the new names and omits deleted rows in both directories

#### Scenario: Loss of coverage

- **WHEN** a volume is disabled or removed after a successful request
- **THEN** previous indexed rows cannot override a newer fallback or unavailable state

#### Scenario: Watch enumeration error

- **WHEN** a refresh after a normal notification or overflow fails with access denied or not found
- **THEN** the consumer receives a failure state with no stale targets and a later successful refresh restores current rows

### Requirement: Watch ownership

The engine SHALL bind watch registration and callbacks to the current owner and accurately reflect lost coverage.

#### Scenario: Release during registration

- **WHEN** a path is released before an earlier registration finishes
- **THEN** the late registration cannot recreate ownership and unrelated pending requests still complete

#### Scenario: Eviction and reuse

- **WHEN** a watched path is evicted or becomes indexed and an old callback arrives
- **THEN** the callback cannot replace the newer listing and an uncovered path is revalidated or marked stale
