## Purpose

Report folder totals accurately without blocking interactive requests.

## ADDED Requirements

### Requirement: Totals preserve units and coverage

The shell SHALL preserve item counts, logical bytes, allocated bytes and the certainty of each value across supported reply versions.

#### Scenario: Distinct totals

- **WHEN** a resolved reply contains 7 items, 9000 logical bytes, 12288 allocated bytes and 7 of 7 known
- **THEN** the consumer reports exactly those three totals with complete allocation coverage

#### Scenario: Legacy and partial allocation

- **WHEN** a legacy reply lacks allocation or a new reply covers fewer than all eligible entries
- **THEN** logical size and count retain their units and allocation is identified as unknown or partial

#### Scenario: Known zero

- **WHEN** all eligible allocations are known and total zero
- **THEN** the display distinguishes zero from unavailable

### Requirement: Aggregate ownership and progress

Each visible folder aggregate SHALL settle for its current target without preventing unrelated requests from progressing.

#### Scenario: Cold selection

- **WHEN** a selected child acquires an indexed identity after the directory initially loads
- **THEN** its own result or explicit unavailable state replaces the pending indicator

#### Scenario: Late and incomplete responses

- **WHEN** selection changes before the previous response and the current response is incomplete
- **THEN** only the current target changes and its pending state ends with an incomplete indication

#### Scenario: Slow subtree

- **WHEN** a large traversal pauses while the same client cancels a search and an independent writer submits a batch
- **THEN** cancellation and the writer can progress before traversal resumes and duplicate aggregate work stays bounded
