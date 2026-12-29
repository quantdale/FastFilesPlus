## Purpose

Publish current directory generations within predictable resource limits.

## ADDED Requirements

### Requirement: Monotonic and bounded publication

The engine SHALL publish directory generations in source order within global directory and byte budgets.

#### Scenario: Racing exports

- **WHEN** an older build is delayed while a more recent listing becomes available
- **THEN** no later generation regresses the visible data and the final revision is delivered

#### Scenario: Repeated requests

- **WHEN** the same visible directory is requested repeatedly without a content or coverage change
- **THEN** each request is satisfied without repeated full-volume counts or full snapshot serialization

#### Scenario: Multiple volumes

- **WHEN** five populated volumes share a 512-directory warmup allowance and demand also needs space
- **THEN** the combined warmup stays within 512 and yields space to requested data before exceeding the byte ceiling

#### Scenario: Oversized demand

- **WHEN** a single requested directory cannot fit even after optional data is excluded
- **THEN** the caller receives an explicit fallback or failure and subsequent smaller requests still succeed

### Requirement: Responsive snapshot consumption

The client SHALL keep foreground input responsive through snapshot decoding and expose only validated current data.

#### Scenario: Blocked decode

- **WHEN** an older snapshot takes longer to decode than a newer available generation
- **THEN** input continues during the delay and late completion cannot replace the current view

#### Scenario: Corrupt mapping

- **WHEN** a mapping fails validation while another is still in use
- **THEN** no partial rows are exposed and a later valid generation can recover
