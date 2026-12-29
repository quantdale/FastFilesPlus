## Purpose

Deliver independent and correctly scoped results to each search pane.

## ADDED Requirements

### Requirement: Pane search ownership

Each pane SHALL own its search lifetime, scope and terminal state independently of focus and work in the other pane.

#### Scenario: Overlapping queries

- **WHEN** both panes search distinct roots on the same connection and focus changes before fallback
- **THEN** both queries settle using their original roots and each callback is retired exactly once

#### Scenario: Navigation or replacement

- **WHEN** a query is cleared, superseded or navigated away from during indexed or local work
- **THEN** that work releases its resources without updating the replacement or cancelling another pane

#### Scenario: Coverage uncertainty

- **WHEN** an empty response comes from a covered unprivileged folder or from a connected peer without proven coverage
- **THEN** the covered result remains authoritative and the uncertain case uses appropriate fallback or explicitly indicates limited coverage

### Requirement: Search membership and bounded progress

Search SHALL respect the selected supported order and visibility across the full eligible set before truncation and bound outstanding fallback work.

#### Scenario: Top results

- **WHEN** the largest visible match ranks 501st in default order and hidden hits occupy earlier slots
- **THEN** descending size with hidden items off includes that match in the correct position among the first 500 eligible results

#### Scenario: Stable relevance

- **WHEN** a late batch arrives after an order change or relevance is selected
- **THEN** obsolete order cannot replace the chosen order and relevance retains its ranking

#### Scenario: Slow consumer

- **WHEN** rapid queries scan a wide directory and many productive folders while UI delivery pauses
- **THEN** worker and queued result counts remain bounded and the current query eventually delivers a final result or explicit failure
