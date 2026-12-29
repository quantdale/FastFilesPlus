## Purpose

Rank storage rows over the selected category and size metric before limiting results.

## ADDED Requirements

### Requirement: Eligible storage rankings

Each storage ranking SHALL apply the committed classification, selected category, time window and size metric to all eligible items before limiting rows.

#### Scenario: Filtered-out leaders

- **WHEN** 500 larger videos and one document are scanned and the document category is selected
- **THEN** the document leads the category even though it missed the global cutoff

#### Scenario: Changed metric

- **WHEN** a sparse logical leader and an allocated-size leader trade places when the metric changes
- **THEN** membership, order, bars and totals match exhaustive ranking under each metric without a new filesystem walk

#### Scenario: Edited category

- **WHEN** a committed custom extension moves a file between categories
- **THEN** affected labels, rankings and totals update together and cancelled preferences have no effect

### Requirement: Responsive ranking refresh

Repeated painting SHALL avoid full-tree category recomputation and display only results valid for the current tree and settings.

#### Scenario: Rapid switching

- **WHEN** categories and metrics change while a new tree arrives
- **THEN** the final selection wins, unchanged paints perform no full-tree ranking and retained variants stay bounded
