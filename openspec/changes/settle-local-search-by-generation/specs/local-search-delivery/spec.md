## Purpose

Deliver current local results with the requested ordering and scope.

## ADDED Requirements

### Requirement: Current local settlement

Local search SHALL preserve the current terminal result and end loading despite obsolete writers and transient wake failures.

#### Scenario: Out-of-order final

- **WHEN** A pauses at publication and resumes after B has posted its final batch in the same pane
- **THEN** only B settles the pane and a simultaneous search in the other pane remains independent

#### Scenario: Lost wake

- **WHEN** the current terminal post fails with no subsequent input or results
- **THEN** the live pane receives one terminal outcome via recovery and a closed pane retains no queued payload

### Requirement: Scope and ordered membership

Local fallback SHALL apply the resolved scope and effective comparison before capping results.

#### Scenario: Child match

- **WHEN** a match exists only in a subdirectory and fallback runs after disconnect or legacy rejection
- **THEN** Current Folder excludes it and Current Folder + Subfolders includes it when visited

#### Scenario: Configured first page

- **WHEN** more than 500 eligible rows compete under each folder grouping, natural ordering and sort direction
- **THEN** ordered IDs and truncation agree with the configured exhaustive comparator including Type ties and late winners

### Requirement: Bounded fallback scan

Local search SHALL budget cached and live candidates together and limit retained paths independently of total matches.

#### Scenario: Wide overlapping inputs

- **WHEN** a broad cached search overlaps live folders and one directory exceeds the work budget
- **THEN** stopping is checked between bounded batches, partial coverage is disclosed and rows remain unique within the documented scratch bound

#### Scenario: Cancelled cache traversal

- **WHEN** a query is replaced during a long snapshot pass
- **THEN** it stops at a bounded checkpoint and releases retained search state without publishing over its successor
