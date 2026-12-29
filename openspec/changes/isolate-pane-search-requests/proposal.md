## Why

A search in one pane can supersede work in another with no terminal reply. Coverage, order and visibility can diverge between execution paths.

## What Changes

- Track each search through cancellation, fallback and completion.
- Apply supported ordering and visibility before truncation.
- Bound local workers and progressive updates.

## Capabilities

### New Capabilities

- `pane-search-lifecycle` — Deliver independent and correctly scoped results to each search pane.

### Modified Capabilities

None.

## Impact

Shell, engine client and search coordinator. Coordinate with align-indexed-search-results and preserve existing peer compatibility.
