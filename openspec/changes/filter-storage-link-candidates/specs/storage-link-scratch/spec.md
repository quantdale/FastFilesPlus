## Purpose

Reduce hard-link scratch without weakening exact allocation accounting.

## ADDED Requirements

### Requirement: Lossless duplicate screening

Storage accounting SHALL use full identity equality before grouping aliases and reduce scratch on predominantly unique populations.

#### Scenario: Unique and colliding IDs

- **WHEN** distinct files deliberately share screening buckets, low ID halves or IDs on different volumes
- **THEN** all distinct files remain separately charged and the common unique workload uses less scratch than the full-table reference

#### Scenario: First member and saturation

- **WHEN** a duplicate occurs late or candidate screening saturates
- **THEN** the first member participates and exact grouping preserves all aliases, totals and uncertainty even on fallback

### Requirement: Stable allocation owners

Hard-link resolution SHALL retain deterministic path choice and measured allocation with bounded comparison scratch.

#### Scenario: Reverse traversal

- **WHEN** a deep group with mixed-case and Unicode names has known allocation on only one member and is visited in reverse order
- **THEN** the same path owns the charge, measured and estimated totals agree with the oracle and aliases remain navigable

#### Scenario: Interrupted resolution

- **WHEN** a scan is cancelled while resolving a large group
- **THEN** temporary maps and buffers are released and no unfinished accounting is marked complete
