## 1. Reproduce and baseline

- [x] 1.1 Pause a writer after dequeue and install a second session. Repeat with failure after the old write and with no pipe at lookup. Tag all observed frames and settlements by connection.
- [x] 1.2 Force each client worker spawn to fail in turn and reenter the same request type from its synchronous rejection callback under a watchdog.

- [x] 1.3 Pause after snapshot installation and before announcement. Reconnect from generation 100 to 1, reverse two same-session notifications and fail the last mapping open once.

## 2. Implement

- [x] 2.1 Capture an immutable session-specific pipe and register pending requests against that session at admission. Fence old retirement across every callback family and release acknowledgement.
- [x] 2.2 Detach callback ownership before invocation. Roll back all started workers on failure without blocking on unreleased locks.

- [x] 2.3 Order decoded announcements by active session and installed generation. Add bounded, supersedable retry for transient last-generation failures and explicit stale status on exhaustion.

## 3. Verify

- [x] 3.1 Run client unit tests and ipc_acceptance with two fake peers, delayed errors and repeated start/stop. Assert no cross-session commands, exact callback balance and stable handle counts.
- [x] 3.2 Extend P4 decode tests for low-generation reconnect, reversed announcement, same-generation recovery, corrupt bytes and failure of each of the five startup workers.
