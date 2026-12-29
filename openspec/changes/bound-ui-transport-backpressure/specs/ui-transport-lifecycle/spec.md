## Purpose

Bound pipe backlog and retire failed connections promptly.

## ADDED Requirements

### Requirement: Bounded and fair transport

Each connection SHALL bound queued reply bytes and frames, preserve discrete reply order and give current state notifications a chance to progress.

#### Scenario: Slow peer

- **WHEN** one peer stops reading during a burst while a healthy peer remains active
- **THEN** retained data stays within the configured limits, required replies arrive in order or the affected session fails explicitly, and the healthy peer progresses

#### Scenario: Sustained traffic

- **WHEN** a draining client receives continuous replies while status and directory generations advance
- **THEN** the latest pending state is delivered within the defined fairness bound even before discrete traffic stops

### Requirement: Responsive session retirement

The window thread SHALL remain responsive through pipe delays and each failed session SHALL settle work and release resources once.

#### Scenario: Failed worker start

- **WHEN** either connection worker cannot start
- **THEN** the half-created session releases its registration, handles and any started worker

#### Scenario: Stalled or partial write

- **WHEN** a write stalls or fails mid-frame while cancellation and stop are requested
- **THEN** the UI continues processing input, stop can interrupt the wait and no new frames reuse the ambiguous session

#### Scenario: Reconnect loop

- **WHEN** a client repeatedly reconnects after writer failure with outstanding callbacks
- **THEN** each pending callback settles once and retained worker handles return to a bounded steady state before process shutdown
