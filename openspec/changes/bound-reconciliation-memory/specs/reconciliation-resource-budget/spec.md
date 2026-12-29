## Purpose

Limit reconciliation memory and writer stalls without weakening deletion safeguards.

## ADDED Requirements

### Requirement: Bounded reconciliation work

A full reconciliation SHALL bound resident scratch and permit unrelated foreground progress without pruning entries on unproven coverage.

#### Scenario: Large unchanged volume

- **WHEN** an unchanged pass exceeds the configured resident tracking budget
- **THEN** working memory stays bounded, no observed identity is removed and the pass avoids redundant entry or name-index writes

#### Scenario: Concurrent mutation

- **WHEN** an entry is added or changed while a removal batch is staged or the configuration changes
- **THEN** the stale pass cannot delete the newer identity or claim completion for obsolete coverage

#### Scenario: Late enumeration failure

- **WHEN** enumeration fails near the end of a large pass
- **THEN** no absence inferred from incomplete coverage authorizes pruning

### Requirement: Committed chunk visibility

Once a removal is query-visible, all eligible search paths SHALL exclude that identity even when subsequent chunks fail.

#### Scenario: Paused sweep

- **WHEN** a compact query starts after the first visible removal chunk while a later chunk is paused
- **THEN** the removed identity is absent and unrelated work can progress

#### Scenario: Partial failure

- **WHEN** a later chunk rolls back and the engine restarts
- **THEN** committed removals stay reflected, untouched entries survive and a complete retry converges
