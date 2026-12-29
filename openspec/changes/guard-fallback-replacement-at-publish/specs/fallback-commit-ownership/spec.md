## Purpose

Protect the approved name and directory payload through fallback moves.

## ADDED Requirements

### Requirement: Directory move evidence

Fallback moves SHALL remove a source directory only while the original and destination identities and preservation of directory-owned data are established.

#### Scenario: Changed directory pair

- **WHEN** the empty source path is rebound or its recorded destination disappears before post-order cleanup
- **THEN** the replacement or surviving original remains untouched and the move reports which directory could not be verified

#### Scenario: Named data on an empty folder

- **WHEN** a directory with no child entries has a named stream or stream enumeration fails
- **THEN** the source remains until all required data is proven preserved and uncertainty is reported

#### Scenario: Unchanged directories

- **WHEN** an ordinary nested tree containing empty directories is moved successfully
- **THEN** destination structure matches and verified source directories are removed in post-order

### Requirement: Conditional replacement and cleanup

Publication SHALL preserve unapproved occupants. Source deletion SHALL require protected evidence for all streams and the outcome SHALL reflect metadata and cleanup failures.

#### Scenario: Last instant rename

- **WHEN** a second actor tries to replace the approved name or its parent between final validation and rename
- **THEN** the operation either prevents the exchange through commit or preserves the competing occupant and reports a conflict

#### Scenario: Stream drift

- **WHEN** an independent writer attempts a same-size edit to a source or destination stream after verification
- **THEN** the edit is excluded through removal or the original survives and the conflict is reported

#### Scenario: Metadata failures

- **WHEN** setting required metadata fails or unlink fails after clearing read-only
- **THEN** the operation reports the actual published state, preserves remaining source data and restores source flags or reports restoration failure
