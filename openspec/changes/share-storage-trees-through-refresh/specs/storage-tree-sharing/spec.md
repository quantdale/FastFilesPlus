## Purpose

Keep storage refresh responsive and recover stalled rankings.

## ADDED Requirements

### Requirement: Shared storage revisions

Coverage-only changes SHALL preserve shared bulk tree data. Category refresh SHALL perform full classification outside UI dispatch and publish coherent results.

#### Scenario: Cancel with shared data

- **WHEN** cache, disk map and analysis share a progressive tree when cancellation or failure arrives
- **THEN** all matching consumers show the correct terminal state with no bulk node or name copies and no unrelated scope changes

#### Scenario: Rapid rule revisions

- **WHEN** two rule changes race old progressive deliveries and a pending ranking
- **THEN** only current labels, colors, totals, ranking and hit data become actionable and each unique tree and rule revision needs at most one completed classification

#### Scenario: Cold cache

- **WHEN** a settings commit affects multiple retained trees
- **THEN** the UI does not walk or copy them synchronously and revisiting a cached scope never exposes stale classification as current

### Requirement: Ranking recovery

A ranking request SHALL reach a result or retryable failure for its current key even when a worker fails.

#### Scenario: Spawn failure

- **WHEN** the ranking thread cannot start
- **THEN** the pending key clears and retrying the same key can succeed without a tree change

#### Scenario: Unexpected exit

- **WHEN** a worker exits while computing a superseded request
- **THEN** the live request is recovered or explicitly failed and stale completion cannot clear a newer request
