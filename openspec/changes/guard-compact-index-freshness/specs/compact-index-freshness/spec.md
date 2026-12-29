## Purpose

Keep search data consistent with committed entries, enabled volumes and durable database state.

## ADDED Requirements

### Requirement: Generation-aware publication
An index SHALL be eligible only for the entries and volume configuration it covers.

#### Scenario: Commit at publication
- **WHEN** a rename commits between snapshot capture and publication and a search begins after the commit
- **THEN** the new name is visible, the old one is absent and the older build cannot clear the outstanding change

#### Scenario: Volume re-enabled
- **WHEN** a two-volume index is built with B disabled and then B is enabled without a file mutation
- **THEN** all-locations search includes matching entries on both available volumes

#### Scenario: Older builder finishes late
- **WHEN** a newer snapshot is published before an older builder finishes
- **THEN** the older result cannot replace the newer generation in memory or on disk

### Requirement: Durable cache eligibility
The engine SHALL reuse only a cache proven to cover the settled database and SHALL retain failed persistence work for bounded retry.

#### Scenario: Late shutdown commit
- **WHEN** a writer commits a same-count edit after the last build or the final rebuild fails
- **THEN** restart never serves that obsolete snapshot as current, including during startup

#### Scenario: Disk write fails
- **WHEN** a build succeeds in memory but disk replacement fails and later becomes possible
- **THEN** search remains correct, the save stays pending and a delayed retry succeeds without a further user mutation
