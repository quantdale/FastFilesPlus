## Why

A failed worker start or post can strand navigation. Blocked enumeration can stall window shutdown and custom preferences can put sorting back on the UI thread.

## What Changes

- Make admission and terminal delivery observable for both job types.
- Retire blocked enumeration under a process budget and perform configured sorting off the UI thread.

## Capabilities

### New Capabilities

- `folder-worker-settlement` — Settle folder loads and filters without blocking the window.

### Modified Capabilities

None.

## Impact

Shell window, folder workers and shared enumeration lifecycle with local search.
