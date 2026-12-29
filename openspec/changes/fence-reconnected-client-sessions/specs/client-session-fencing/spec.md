## Purpose

Keep outgoing frames and pending callbacks bound to the connection that accepted them.

## ADDED Requirements

### Requirement: Transport generation ownership

A frame, callback or acknowledgement SHALL remain bound to its accepting session through completion and retirement.

#### Scenario: Delayed dequeue

- **WHEN** a writer pauses after removing a frame from session A and session B connects before it resumes
- **THEN** B receives no A frame and the old request settles at most once

#### Scenario: Late failure

- **WHEN** A reports a write failure after B registers a request and an acknowledgement
- **THEN** B stays connected and its requests settle only from B outcomes

### Requirement: Recoverable snapshot announcements

The client SHALL publish increasing decoded revisions within the active session and recover or surface failure when the latest revision cannot be read.

#### Scenario: Prior session announcement arrives late

- **WHEN** the previous session pauses after installing generation 100 and resumes after the replacement starts at generation 1
- **THEN** the old announcement cannot suppress generation 2 of the replacement or notify its consumers of generation 100

#### Scenario: Reversed same-session completion

- **WHEN** two decoders complete their notifications in the opposite order to their installations
- **THEN** consumers never observe an older notification after a newer one for that session

#### Scenario: Last generation temporarily unavailable

- **WHEN** the current mapping fails to open once and becomes readable without any further content change
- **THEN** a bounded retry can install the same generation without waiting for a newer one and permanently invalid data never causes an unbounded retry loop

### Requirement: Recoverable client admission

The client SHALL recover from partial worker startup and allow failure callbacks to submit another request without blocking.

#### Scenario: Startup rollback

- **WHEN** any required worker fails to start after zero or more prior successes
- **THEN** the client reports unavailable, releases partial resources and supports a later start

#### Scenario: Reentrant failure

- **WHEN** a rejected search or aggregate submission synchronously requests another operation of that type
- **THEN** the callback returns without deadlock and no request receives duplicate settlement
