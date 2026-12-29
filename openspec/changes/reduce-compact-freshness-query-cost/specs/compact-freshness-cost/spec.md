## Purpose

Reduce database work for proving compact index freshness.

## ADDED Requirements

### Requirement: Complete freshness evidence

Freshness verification SHALL distinguish an authoritative empty store from unreadable, incomplete or mismatched evidence.

#### Scenario: Interrupted metadata read

- **WHEN** preparing, iterating or decoding a required count or volume row fails after earlier rows succeeded
- **THEN** no partial proof authorizes publication or restamping and a later successful read can recover

#### Scenario: Empty and same-count changes

- **WHEN** one store is legitimately empty and another replaces a name without changing row count
- **THEN** empty evidence is treated as valid only after a complete read and the edited store cannot reuse stale contents

### Requirement: Revision-aware population work

The engine SHALL avoid redundant full population counts for the same proven revision without extending shared lock ownership across avoidable database scans.

#### Scenario: Repeated verification

- **WHEN** verification and extraction need population information on one stable snapshot
- **THEN** redundant population traversals fall relative to baseline while exact generation, volume and capacity checks remain intact

#### Scenario: Changed owner

- **WHEN** an unrelated request runs during a delayed count and then the store changes, rolls back or reopens
- **THEN** foreground progress continues and evidence is accepted only for the matching committed state
