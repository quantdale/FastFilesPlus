## Purpose

Keep disk usage views responsive and memory use bounded while large folders are being scanned.

## ADDED Requirements

### Requirement: Bounded progress delivery
Each scan SHALL retain at most one pending intermediate tree and one outstanding UI notification, coalescing superseded updates while preserving the final outcome.

#### Scenario: Slow receiver
- **WHEN** the UI stops consuming notifications across multiple snapshot intervals and then resumes
- **THEN** at most one intermediate tree awaits display, counters do not regress and the latest terminal state is delivered

#### Scenario: Unchanged coverage
- **WHEN** multiple snapshot intervals pass with no newly published directory data
- **THEN** no duplicate full intermediate tree is built and progress counters can still update

#### Scenario: Final accuracy
- **WHEN** a scan finishes while a partial tree awaits display
- **THEN** both storage views receive final counts, rollups and rankings equivalent to a synchronous scan of the same unchanged tree

### Requirement: Terminal scan state
Every accepted scan SHALL terminate as completed, cancelled or failed and a rejected start SHALL clear any pending progress indicator.

#### Scenario: No result tree
- **WHEN** startup is refused or an active scan fails without producing a tree
- **THEN** neither view remains busy for that scan and a new attempt is possible

#### Scenario: Replacement or close
- **WHEN** an old notification is pending during scope change, restart or window destruction
- **THEN** obsolete data cannot update the new scan and pending ownership is released exactly once
