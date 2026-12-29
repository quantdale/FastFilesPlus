## Purpose

Settle folder loads and filters without blocking the window.

## ADDED Requirements

### Requirement: Folder and search admission

Folder loads, filters and local search SHALL settle requests after admission failures, unexpected worker exits and failed delivery.

#### Scenario: Unavailable worker

- **WHEN** both loader starts fail, the filter cannot start or the last search worker unwinds
- **THEN** affected requests leave loading with an actionable outcome and healthy lanes continue

#### Scenario: Slow receiver

- **WHEN** an obsolete full listing waits while newer loads arrive and the last notification fails
- **THEN** pending data is bounded per pane and job kind and the live latest request settles exactly once

### Requirement: Responsive enumeration and preparation

The shell SHALL retire blocked enumeration without synchronously waiting on window destruction and SHALL prepare configured folder ordering off the UI thread.

#### Scenario: Stalled provider

- **WHEN** two reads remain blocked through navigation and repeated window destruction
- **THEN** the UI closes before release, replacement capacity stays bounded and returning workers cannot touch a new owner

#### Scenario: Custom folder sort

- **WHEN** a 50,000-row load or filter finishes with nondefault preferences
- **THEN** the correct order is prepared once off the UI thread and dispatch avoids a second full sort or name signature walk

#### Scenario: Settings change

- **WHEN** visibility or ordering changes during preparation
- **THEN** obsolete rows are discarded or refreshed with current settings while interaction is preserved
