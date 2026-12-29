## Purpose

Bound retired providers and native image memory.

## ADDED Requirements

### Requirement: Retired worker ownership

Preview and image workers SHALL have bounded lifetime accounting across windows with recoverable retirement and independent completion cleanup.

#### Scenario: Head-of-line blocking

- **WHEN** the oldest provider remains blocked through repeated Quick Look opens and closes
- **THEN** later finished handles are released, worker counts plateau and capacity recovers after release

#### Scenario: Reaper admission failure

- **WHEN** the first cleanup worker fails to start
- **THEN** no false running state prevents future cleanup and completed handles are released without a UI join

#### Scenario: Stalled extraction

- **WHEN** an icon or thumbnail resolver ignores cancellation as its owner closes
- **THEN** destruction completes before resolver release and late resources are released exactly once without stale window delivery

### Requirement: Native bitmap admission

Pending native bitmap bytes SHALL stay within the configured budget even for one oversize result.

#### Scenario: Oversize bitmap

- **WHEN** an incoming bitmap exceeds the entire budget while smaller useful items are pending
- **THEN** the oversize result is rejected or reduced without displacing fitting items solely for a rejected allocation and repaint does not trigger an extraction loop

#### Scenario: Boundary size

- **WHEN** an item equals the available byte budget
- **THEN** it may be admitted within the handle limit and all native handles balance on close
