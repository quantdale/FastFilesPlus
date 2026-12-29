## Purpose

Reduce staging and queued path memory during storage scans.

## ADDED Requirements

### Requirement: Compact traversal storage

The scanner SHALL limit retained unused directory capacity and repeated prefix storage without reducing enumeration coverage.

#### Scenario: Many tiny folders

- **WHEN** 100,000 directories each contain one short name
- **THEN** retained staging capacity falls against baseline and counts, names and allocation evidence agree across both enumeration routes

#### Scenario: Wide queue

- **WHEN** a deeply nested parent contributes many child directories while consumers stall
- **THEN** queued prefix bytes or admitted work remain bounded, no valid child is silently dropped and cancellation releases pending work

### Requirement: Lossless snapshot names

Storage name representation SHALL preserve original UTF-16 units, snapshot independence and explicit failure at representation limits.

#### Scenario: Mixed encodings

- **WHEN** a held preview and final snapshot contain Latin-1, wider characters, surrogate pairs and unmatched UTF-16 units
- **THEN** each consumer can retrieve the original units after worker storage is reused or released

#### Scenario: Arena exhaustion

- **WHEN** a reduced test limit prevents representing a nonempty name or offset
- **THEN** the scan reports incomplete coverage or failure and never publishes a complete nameless replacement
