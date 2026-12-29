## Purpose

Avoid repeated full-tree ordering and leaderboard work.

## ADDED Requirements

### Requirement: Cancellable sibling order

Storage rollups SHALL reduce wide-directory sorting work while preserving total order, parent relationships and cancellation responsiveness.

#### Scenario: Wide equal ranges

- **WHEN** allocation sizes repeat across many files and directories including equal logical and physical values
- **THEN** all secondary ties and parent relationships agree with the reference and already ordered work avoids unnecessary movement

#### Scenario: Mid-sort cancellation

- **WHEN** a large flat directory is superseded during sorting
- **THEN** the operation checks cancellation within a bounded amount of work and never exposes a half-applied permutation

### Requirement: Compatible derived results

The scanner and analysis view SHALL avoid redundant compatible ranking work and bound cumulative intermediate work without skipping required results.

#### Scenario: Matching leaderboard

- **WHEN** the initial unfiltered ranking uses compatible metric, category rules, time cutoff, eligibility and row limits
- **THEN** the same complete leaders are available without repeating equivalent heap work

#### Scenario: Different selection

- **WHEN** a metric, category, cutoff or limit changes eligibility
- **THEN** the view obtains a valid complete ranking and never constrains a filtered request to previous global winners

#### Scenario: Trickling progress

- **WHEN** a large scan receives a small number of new directories each interval
- **THEN** progress remains visible, preview age stays within its documented policy, cumulative build work falls and the final tree equals a full reference scan
