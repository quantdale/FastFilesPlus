## Purpose

Bound cold search memory and keep cancellation responsive across all partitions.

## ADDED Requirements

### Requirement: Bounded cold result evaluation

A cold search SHALL evaluate candidates in bounded working memory with ordered membership, paths and truncation identical to a complete reference search.

#### Scenario: Broad query

- **WHEN** a volume-wide query with no selective prefilter returns at most ten results
- **THEN** live candidate records stay within the defined working budget as the volume grows and ordered identities match the reference

#### Scenario: Shared ancestry

- **WHEN** many matches share a deep parent and other rows have missing or cyclic parents
- **THEN** valid paths resolve consistently with bounded repeated probes and cyclic paths terminate without fabricating ancestry

#### Scenario: Fallback

- **WHEN** candidate admission fails after partial staging or an underlying read fails mid-batch
- **THEN** the response contains no duplicated or falsely complete prefix and preserves the established failure semantics

### Requirement: Cancellation after uneven partition completion

Obsolete searches SHALL stop remaining work at bounded checkpoints even after their first partition finishes.

#### Scenario: Slow tail

- **WHEN** the first partition finishes while a slow partition is paused and cancellation is requested
- **THEN** resumed work observes cancellation within the declared work interval and releases the read view before exhausting the tail
