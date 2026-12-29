## Why

The freshness routine runs a grouped count across entries on multiple startup, rebuild and shutdown paths. It also defaults missing evidence on errors.

## What Changes

- Make failed evidence reads explicit and ineligible for freshness.
- Avoid redundant population scans at a proven database revision while preserving mutation and volume checks.

## Capabilities

### New Capabilities

- `compact-freshness-cost` — Reduce database work for proving compact index freshness.

### Modified Capabilities

None.

## Impact

Engine pipeline, SQLite metadata and read sessions. Any durable optimization needs a compatible migration and rollback path.
