## Purpose

Bound folder aggregate subscribers and prevent stale or lost replies.

## ADDED Requirements

### Requirement: Eligible shared traversals

A subscriber SHALL receive a terminal result from a traversal covering at least the revision visible at admission or an explicit failure.

#### Scenario: Cancellation gap

- **WHEN** the last subscriber disconnects and a new caller arrives after cancellation is observed but before cleanup
- **THEN** the new caller either receives a new traversal result or a terminal failure

#### Scenario: Committed change

- **WHEN** a second subscriber arrives after a subtree commit while an older read is suspended
- **THEN** the second subscriber cannot inherit pre-commit totals as current

### Requirement: Finite subscriber retention

The service and client SHALL bound retained demand per subscriber and key while preserving independent client progress.

#### Scenario: Hot key

- **WHEN** many duplicate requests arrive for one paused traversal while a second client requests a different folder
- **THEN** retained waiter and callback counts remain within defined caps, excess requests settle explicitly and unrelated work progresses

#### Scenario: Recovery

- **WHEN** an overloaded key completes after some clients disconnect
- **THEN** only live accepted waiters receive one result each and all retained demand drains
