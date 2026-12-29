## Why

The client checks a queued generation separately from acquiring the pipe. A delayed writer can cross reconnect boundaries or retire newer requests.

## What Changes

- Bind the pipe, frame and pending work to one session.
- Roll back partial worker startup and allow callbacks to reenter safely.
- Keep decoded snapshot announcements session-specific and recover a temporarily unreadable latest generation.

## Capabilities

### New Capabilities

- `client-session-fencing` — Keep outgoing frames and pending callbacks bound to the connection that accepted them.

### Modified Capabilities

None.

## Impact

UI engine client and pipe fixtures. Retain established transport bounds and framing.
