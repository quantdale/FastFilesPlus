## Purpose

Bind preview and status deliveries to live windows and current selections.

## ADDED Requirements

### Requirement: Current Quick Look target

Quick Look SHALL display only the requested item from the current window lifetime and retire old work before any early target rejection.

#### Scenario: Reopen

- **WHEN** a user closes via Escape, Space or the window close button during decode and opens another file
- **THEN** the new window receives its own result and no old completion can update it

#### Scenario: Unavailable next item

- **WHEN** a slow preview is followed by an oversized item, a folder or a cloud placeholder
- **THEN** a delayed prior result cannot replace the current explanation or trigger hydration

#### Scenario: Missing target

- **WHEN** an explicit target has left the sibling list
- **THEN** an unrelated first sibling is never substituted silently

### Requirement: Receiver-owned results

Preview and settings results SHALL release their payloads when superseded or abandoned without relying on message delivery after destruction.

#### Scenario: Successful post then close

- **WHEN** a result is queued successfully and the receiving window closes before dispatch
- **THEN** all payload and worker ownership drains once even if the window identifier is reused

#### Scenario: Selection burst

- **WHEN** rapid navigation supersedes many expensive files
- **THEN** queued decodes and retained result bytes stay bounded and the final target settles without waiting for all obsolete requests
