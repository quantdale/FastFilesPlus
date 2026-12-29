## Purpose

Ensure parallel search and storage work terminates safely when worker capacity changes or a job fails.

## ADDED Requirements

### Requirement: Worker admission
Search and storage requests SHALL finish with a complete result or explicit failure when some or all workers cannot start.

#### Scenario: Missing workers
- **WHEN** the first, middle or every requested worker fails to start
- **THEN** no caller waits for absent workers and successful results match a serial reference

#### Scenario: Capacity recovery
- **WHEN** a subsequent request runs after a failed admission
- **THEN** capacity is available according to live workers and the new request finishes

### Requirement: Failure containment
An execution scope SHALL settle all admitted work before releasing borrowed input and SHALL never report a failed partition as complete.

#### Scenario: Search unwinds
- **WHEN** the caller or a worker unwinds while another partition still reads the query
- **THEN** all readers leave before the input is released and the request cannot return partial success

#### Scenario: Storage interruption
- **WHEN** a scan worker fails with queued directories while cancellation or shutdown begins
- **THEN** waiters wake, outstanding jobs settle once, no successful final tree is emitted and the next scan can run
