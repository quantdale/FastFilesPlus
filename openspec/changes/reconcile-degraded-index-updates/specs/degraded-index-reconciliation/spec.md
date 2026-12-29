## Purpose

Reconcile folder crawls with fewer redundant index writes.

## ADDED Requirements

### Requirement: Safe reconciliation of indexed absences

A completed folder crawl SHALL remove proven stale index identities without removing entries whose absence is uncertain.

#### Scenario: Deleted between walks

- **WHEN** a previously indexed file is deleted and its scope is fully covered again
- **THEN** the old identity disappears from listings and search including after restart

#### Scenario: Uncertain coverage

- **WHEN** enumeration fails, configuration changes or a newer mutation overlaps a sweep
- **THEN** the pass cannot prune unproven or newly changed identities and preserves retry information

#### Scenario: Rename across phases

- **WHEN** a tracked identity moves between directories during a multiphase crawl
- **THEN** reconciliation preserves the current identity and never treats an unchanged observation as missing

### Requirement: Mutation-sensitive maintenance

Index maintenance SHALL distinguish observations from effective committed changes while preserving repair and replay correctness.

#### Scenario: Identical repeat

- **WHEN** a healthy index receives an identical complete walk
- **THEN** all observed identities count toward coverage with no redundant name-term rewrites or compact invalidation caused by those rows

#### Scenario: Metadata and name edits

- **WHEN** a masked update changes only allocation from unknown to zero and a second record is renamed
- **THEN** allocation becomes known zero, untouched fields survive and only affected names require term changes

#### Scenario: Rollback

- **WHEN** a transaction fails after computing a change set
- **THEN** no uncommitted result becomes visible or receives completion credit and replay converges to a clean rebuild
