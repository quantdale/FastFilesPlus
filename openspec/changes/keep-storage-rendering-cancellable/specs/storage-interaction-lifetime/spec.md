## Purpose

Keep scan replacement and treemap rendering responsive within a pixel budget.

## ADDED Requirements

### Requirement: Recoverable scan retirement

The shell SHALL settle the current scan even if notification fails and remain interactive during cancellation and replacement.

#### Scenario: Failed last wake

- **WHEN** the final wake fails after a progressive result has been displayed
- **THEN** both views eventually exit scanning and label incomplete data correctly without retaining the abandoned final payload indefinitely

#### Scenario: Late cancellation

- **WHEN** a new scope is selected while the previous scan is blocked in enumeration or final rollup
- **THEN** input remains responsive, retired work stays bounded and no old success overrides the current scope

### Requirement: Bounded interactive treemap

A treemap SHALL bound concurrent rendering resources and bind displayed pixels, hit testing and interaction state to a consistent revision.

#### Scenario: Oversized display

- **WHEN** high DPI or rapid resizing exceeds the rendering budget or device upload fails
- **THEN** the view falls back within the budget and avoids repeating the same failed full bake on every paint

#### Scenario: Progressive reorder

- **WHEN** a selected folder changes position as a new tree is published
- **THEN** zoom and selection stay on the surviving identity and hit testing resolves the displayed image

#### Scenario: Removed target

- **WHEN** a zoomed folder disappears while an older render completes
- **THEN** the view falls back to a valid ancestor or root and the late image cannot retarget clicks
