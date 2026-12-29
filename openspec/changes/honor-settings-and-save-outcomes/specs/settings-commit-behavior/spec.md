## Purpose

Persist settings deliberately and honor saved preferences.

## ADDED Requirements

### Requirement: Deliberate settings persistence

Only confirmed settings SHALL become durable and the dialog SHALL report unsuccessful or partial saves accurately.

#### Scenario: Cancelled draft

- **WHEN** a user edits another page, adds a volume and cancels
- **THEN** neither change reaches disk or changes running indexing configuration

#### Scenario: Partial failure

- **WHEN** one destination fails during a settings and shortcuts save
- **THEN** the user can identify persisted and unsaved changes, retry failed edits and avoid false success notifications

#### Scenario: Stale window

- **WHEN** an older window closes or saves an unrelated preference after a newer settings commit
- **THEN** newer unrelated values survive reload and restart

### Requirement: Effective preferences

The shell SHALL honor committed sort, default search scope, terminal and preview choices when the corresponding features run.

#### Scenario: Sorting and scope

- **WHEN** folder grouping and natural ordering are disabled and a default scope is selected
- **THEN** mixed file and folder names follow that comparator and a new search uses the saved scope without overriding an explicit current choice

#### Scenario: Preview and terminal

- **WHEN** automatic preview is disabled and a specific installed terminal is selected
- **THEN** selection starts no automatic preview and opening a terminal uses the chosen program in the selected directory
