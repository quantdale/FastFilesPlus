## Purpose

Keep operation queues, rollback and history consistent across worker and message failures.

## ADDED Requirements

### Requirement: Reliable file operation settlement

Every admitted file operation SHALL reach one terminal outcome and reconcile its history exactly once despite worker or notification failures.

#### Scenario: No viable worker

- **WHEN** startup fails before or after a request is queued or a worker wake cannot be posted
- **THEN** the request either runs once on a viable worker or fails explicitly and outstanding state clears

#### Scenario: Lost completion wake

- **WHEN** a filesystem change completes and the terminal wake fails then retries twice
- **THEN** the UI converges on the committed result and history advances once without repeating the change

### Requirement: Recoverable rename rollback

Any failed batch rollback SHALL identify the actual remaining file location and prevent replay against another occupant.

#### Scenario: Blocked rollback

- **WHEN** cancellation follows staging and a new file occupies the original name
- **THEN** the new file survives, the staged file remains recoverable at a reported location and retry cannot target the occupant

#### Scenario: Partial commit

- **WHEN** a cyclic rename fails after one commit and another restore is blocked
- **THEN** the reported committed and recoverable identities agree with the actual files
