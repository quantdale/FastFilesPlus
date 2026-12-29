## Purpose

Preserve folder interaction while listings change.

## ADDED Requirements

### Requirement: Stable same-folder refresh

An update SHALL retain unaffected interaction state and keep all dependent views consistent with surviving identities.

#### Scenario: Unrelated generation

- **WHEN** another folder publishes while a row is being renamed
- **THEN** the draft, focus, selection and scroll anchor survive without rebuilding the unchanged list

#### Scenario: Changed folder

- **WHEN** rows reorder and the edited item is removed or replaced under the same name
- **THEN** surviving identities stay selected, the draft cannot target the replacement and inspector and automation reflect the current list

### Requirement: Interactive listing operations

The shell SHALL keep input responsive during slow folder access and avoid work proportional to all rows on repeated unchanged status reads.

#### Scenario: Slow navigation

- **WHEN** a cold folder read stalls while the user types a filter and then navigates away
- **THEN** the new location remains interactive and late work cannot change its rows

#### Scenario: Large filter

- **WHEN** successive edits filter a large listing to a few matches
- **THEN** only the latest edit settles and rejected entries do not require complete display rows

#### Scenario: Stable totals

- **WHEN** a large folder is sorted and its selection changes before repeated repaints
- **THEN** displayed summaries match a full recomputation without repeated full-list scans or full-row clones per repaint
