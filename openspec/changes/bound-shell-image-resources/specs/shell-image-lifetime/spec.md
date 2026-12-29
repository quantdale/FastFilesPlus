## Purpose

Bound native image ownership and refresh replaced content.

## ADDED Requirements

### Requirement: Bounded image ownership

The shell SHALL bound queued, active, ready and converted image resources even if the original viewport never returns.

#### Scenario: Abandoned completions

- **WHEN** a user scrolls through many distinct images without revisiting completed keys
- **THEN** pending handles, decoded bytes and queued work plateau within documented limits while visible items can still load

#### Scenario: Repeated paints

- **WHEN** a slow extraction is requested again on each repaint
- **THEN** only one extraction for that key and revision runs and pending ready notifications stay bounded

#### Scenario: Teardown

- **WHEN** a flush, failed notification or shutdown races a completion
- **THEN** every discarded native resource is released once and no retired result is installed

### Requirement: Current image identity

Visible images and preview failures SHALL belong to the current content revision and respect existing cloud access restrictions.

#### Scenario: Same path replacement

- **WHEN** a file is replaced after a success or failure while an old preview is still pending
- **THEN** new content can be shown or retried and late old content cannot overwrite it

#### Scenario: Placeholder

- **WHEN** a dehydrated placeholder becomes visible during a cache refresh
- **THEN** prefetch does not cause a recall
