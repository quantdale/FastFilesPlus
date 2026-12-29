## Purpose

Retire directory watches, subscriptions and server callbacks safely across shutdown.

## ADDED Requirements

### Requirement: Deterministic watch retirement

Shutdown SHALL leave no live watch, worker or retaining callback associated with the stopped server.

#### Scenario: Late registration

- **WHEN** a worker resumes registration after shutdown has begun
- **THEN** shutdown either prevents or retires the watch and no callback survives completion

#### Scenario: Repeated startup

- **WHEN** the complete engine graph starts and stops repeatedly within one process
- **THEN** dropping external owners releases each stopped graph and native handle counts return to baseline

### Requirement: Independent directory demand

A directory request SHALL preserve newer ownership and either deliver the listing or signal an explicit failure to each affected requester.

#### Scenario: Owner reversal

- **WHEN** an old installation or subtree release finishes after a newer registration for the same path
- **THEN** only the newer owner remains and the next change reaches it

#### Scenario: Queue pressure

- **WHEN** multiple clients share one failed path, fill the queue or encounter zero viable workers
- **THEN** no current requester silently loses its only resolution and unrelated requests can recover
