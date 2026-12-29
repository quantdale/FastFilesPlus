## Purpose

Bound path storage and avoid repeated name-only matching within one query.

## ADDED Requirements

### Requirement: Bounded path evaluation

Search SHALL limit retained ancestor and parent path bytes across workers without changing membership, ranking or path comparison.

#### Scenario: Path cutoff

- **WHEN** a fixed top K search encounters many distinct losing parents sharing a deep prefix
- **THEN** path scratch plateaus within its declared budget plus bounded active path workspace and both sort directions match the reference including ties

#### Scenario: Mixed predicates

- **WHEN** many siblings share a parent but differ on basename, metadata or one OR branch
- **THEN** only parent-invariant work is reused and the result agrees with canonical evaluation

### Requirement: Safe reuse of expensive name predicates

Any expression reuse SHALL be query-local, byte-bounded and valid for the exact name predicate and input. The ordinary evaluator SHALL remain available.

#### Scenario: Repeated basenames

- **WHEN** identical raw names occur across parents and volumes with different metadata
- **THEN** a retained optimization reduces expensive name evaluations and still evaluates per-row conditions independently

#### Scenario: Collision or interruption

- **WHEN** a sampled table collides, a query is cancelled or the names are predominantly unique
- **THEN** the matcher verifies exact equality or recomputes, stores no incomplete decisions and releases query memory on exit
