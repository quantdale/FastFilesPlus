## Purpose

Keep journal liveness and durable replay positions truthful.

## ADDED Requirements

### Requirement: Journal reader liveness

The engine SHALL detect unexpected stream termination and recover eligible subscriptions without reviving intentionally closed streams.

#### Scenario: Failure before or after open

- **WHEN** volume setup fails, a read terminates unexpectedly or a reader panics
- **THEN** the session cannot remain indefinitely active without a reader and bounded recovery resumes or exposes degraded state

#### Scenario: Pause and reconnect

- **WHEN** a paused, removed or disabled volume receives late frames during recovery
- **THEN** stale frames are ignored and only eligible subscriptions restart without duplicate readers

### Requirement: Durable journal progress

Resume positions SHALL cover only committed work or a proven reconciled baseline for the same journal identity.

#### Scenario: Interrupted opening

- **WHEN** a stream advertises a tail beyond committed coverage and disconnects before delivering the backlog
- **THEN** restart replays the uncovered range or performs reconciliation before declaring current coverage

#### Scenario: Replacement and write failure

- **WHEN** the journal identity changes or a checkpoint write fails immediately before restart
- **THEN** an incomplete baseline cannot be mistaken for completed coverage and replay neither loses nor regresses committed changes

#### Scenario: Split buffer

- **WHEN** a read spans multiple batches and disconnect occurs at any boundary including an empty filtered tail
- **THEN** resumption cannot skip unsent changes and duplicate boundary delivery has no additional visible effect

### Requirement: Owned artifact exclusion

Compact invalidation SHALL distinguish engine-managed files from user files with identical basenames.

#### Scenario: Same name elsewhere

- **WHEN** a user creates or renames a file to diagnostics.log or fastfiles.db outside managed locations
- **THEN** indexed results reflect the change while genuine managed writes do not drive a continuous rebuild cycle
