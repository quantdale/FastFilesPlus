## 1. Reproduce and baseline

- [x] 1.1 Simulate a nonreading client beside a healthy client. Capture queued frames and bytes, oldest status age, cancel latency, UI pump delay and open handles.
- [x] 1.2 Inject each spawn failure, a partial frame, write timeout and stop during a blocked write. Trace ownership through callback settlement.

## 2. Implement

- [x] 2.1 Bound engine admission by frames and bytes, preserve discrete order and schedule replaceable state fairly. Fail overloaded sessions explicitly.
- [x] 2.2 Coordinate worker startup, abort and cleanup. Cancel both endpoints on writer failure and reap completed threads during normal operation.
- [x] 2.3 Move UI writes behind bounded asynchronous submission. Keep stop independently signalable and drain or fail callbacks on retirement.

## 3. Verify

- [x] 3.1 Extend ipc_acceptance and c3_engine_concurrency_probes with sustained mixed traffic and a second healthy connection. Assert ordering, fair progress, bounded memory and no frame reuse after failure.
- [x] 3.2 Run repeated reconnect and shutdown cycles with watchdogs. Compare UI input p95 and handle counts before process exit.
