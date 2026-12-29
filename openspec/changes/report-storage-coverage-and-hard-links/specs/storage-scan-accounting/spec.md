## Purpose

Distinguish partial listings, estimated allocation and shared file storage.

## ADDED Requirements

### Requirement: Truthful scan coverage

A storage view SHALL distinguish finished, complete, partial and estimated totals and preserve known zero allocation.

#### Scenario: Interrupted listing

- **WHEN** fallback enumeration returns several entries and then an error other than normal end
- **THEN** usable entries remain available while affected totals and the overall scan indicate incomplete coverage

#### Scenario: Mixed allocation

- **WHEN** a folder contains a known zero allocation, an unknown allocation and an empty subfolder
- **THEN** both views distinguish the known zero from unknown and never describe the combined estimate as exact

### Requirement: Shared storage attribution

Storage reporting SHALL preserve every navigable alias and count measured allocation only once for a proven shared file within the selected scope.

#### Scenario: Two names

- **WHEN** two folders on one volume contain hard links to one file
- **THEN** both paths remain navigable and the shared physical total is charged once with stable attribution across scan orders

#### Scenario: Alias removed

- **WHEN** the previously charged alias disappears while another remains
- **THEN** the remaining alias receives the physical charge and the total is consistent with a fresh scan

#### Scenario: Uncertain identity

- **WHEN** different volumes reuse a numeric identifier or a provider cannot supply reliable identity
- **THEN** distinct files stay separate and any unverified physical total is identified as an estimate
