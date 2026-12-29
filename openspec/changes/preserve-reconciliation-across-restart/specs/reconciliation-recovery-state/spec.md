## Purpose

Keep recovery pending through durable removal and bound spill work.

## ADDED Requirements

### Requirement: Durable recovery intent

An invalidated volume SHALL remain in recovery across reconnects and restarts until an authoritative sweep and its completion metadata succeed.

#### Scenario: Lost seen set

- **WHEN** a pre-gap deletion exists and the engine restarts after recording a partial recovery cursor
- **THEN** it rebuilds missing coverage before removing absent rows and never publishes a complete baseline containing the stale deletion

#### Scenario: Commit failure

- **WHEN** restart occurs after a removal chunk or a failed final metadata commit
- **THEN** recovery remains pending and replay preserves present rows and converges to a clean rebuild

#### Scenario: Ordinary initial scan

- **WHEN** a genuine first scan resumes with a valid checkpoint
- **THEN** it retains safe cursor progress independently of reconciliation state

### Requirement: Bounded merge progress

Reconciliation SHALL avoid shared engine lock ownership during spill I/O, limit merge amplification and reject stale or incomplete evidence.

#### Scenario: Paused merge

- **WHEN** a spill writer stalls while a different volume receives a foreground request
- **THEN** the request progresses before the writer is released and a superseded merge cannot authorize removals

#### Scenario: Growing run count

- **WHEN** fixed-size distinct runs cross 16, 31 and 46 and continue at increasing scale
- **THEN** cumulative merge work grows at most logarithmically per input record under bounded fan-in and retained memory and open readers stay within documented budgets

#### Scenario: Failed spill

- **WHEN** scratch space runs out or a merge fails mid-pass
- **THEN** no incomplete seen set drives deletion and retry starts from trusted evidence
