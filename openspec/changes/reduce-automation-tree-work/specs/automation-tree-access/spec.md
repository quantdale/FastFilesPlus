## Purpose

Keep accessibility focus correct and navigation efficient in large lists.

## ADDED Requirements

### Requirement: Resolvable automation focus

The automation focus target SHALL resolve to the same live item the active pane displays.

#### Scenario: Search results

- **WHEN** a client attaches after keyboard focus moves into search results
- **THEN** the focused provider identifies the same result and supports the advertised actions

#### Scenario: Removed row

- **WHEN** the user changes pane or deletes a focused result before an action arrives
- **THEN** focus resolves to the current target or clears and stale actions cannot affect a replacement

### Requirement: Scalable automation access

Automation SHALL preserve offscreen navigation while limiting structural work to changed data and keeping complete sibling traversal linear in row count.

#### Scenario: No active client

- **WHEN** a large stable list receives repeated selection and paint changes before first attachment
- **THEN** the shell avoids repeated full tree materialization and first attachment exposes current state

#### Scenario: Bidirectional traversal

- **WHEN** an attached client walks every sibling forward and backward including offscreen items
- **THEN** each row is reachable once per direction with total child inspections and copies linear in list length

#### Scenario: Selection only

- **WHEN** an attached client observes repeated selection changes without row mutations
- **THEN** focus and selection events remain current without rebuilding all unchanged names and child arrays
