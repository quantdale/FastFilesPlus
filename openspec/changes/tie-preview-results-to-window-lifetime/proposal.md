## Why

Quick Look can retain a controller bound to a destroyed window or display the previous file. Posted payloads can outlive their receivers.

## What Changes

- Fence popup lifetime, target changes and late preview results.
- Reclaim abandoned payloads and avoid decoding obsolete work.

## Capabilities

### New Capabilities

- `window-result-ownership` — Bind preview and status deliveries to live windows and current selections.

### Modified Capabilities

None.

## Impact

Quick Look, preview controller, settings volume status and shell message lifetime.
