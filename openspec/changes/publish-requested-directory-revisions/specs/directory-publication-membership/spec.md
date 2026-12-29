## Purpose

Publish requested directories from a coherent working set.

## ADDED Requirements

### Requirement: Demand visibility

A requested directory SHALL receive a usable current publication or an explicit outcome even when cached demand exceeds the mapping budget.

#### Scenario: Alternating demand

- **WHEN** A and B fit separately and an unchanged A is requested after B displaced it
- **THEN** A is made available again within budget and subsequent unchanged visible A requests avoid redundant exports

#### Scenario: Failed demand retry

- **WHEN** two current paths await a generation and both combined and demand-only publication fail
- **THEN** each affected request receives an error or completes through bounded recovery without unrelated requests being failed

### Requirement: Publication handoff

The publisher SHALL acknowledge only covered revisions and transfer ownership atomically when outstanding demand changes.

#### Scenario: Oversize race

- **WHEN** a worker inserts B or replaces oversized A after capture but before oversize accounting
- **THEN** errors refer only to current owners and B is included or remains pending until delivered

#### Scenario: Final unlock race

- **WHEN** a new revision is requested between the last pending decision and publisher retirement
- **THEN** one owner services it without a third request and every waiter observes a matching outcome

#### Scenario: Retry exhaustion

- **WHEN** a sustained burst exhausts supersession retries and then stops
- **THEN** the last valid working set reaches clients and no stale generation is certified as current
