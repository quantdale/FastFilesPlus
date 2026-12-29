## 1. Reproduce and baseline

- [x] 1.1 Use AfterInsertBeforeWatchRegister to race stop, release and reversed registrations. Hold only weak references after teardown and count native watches, threads and handles.
- [x] 1.2 Block directory workers, fill the 32-entry queue and add a shared failing path from two clients. Simulate zero worker admission.

## 2. Implement

- [x] 2.1 Quiesce admission and worker callbacks before final watch cleanup. Break server ownership cycles in normal shutdown and startup rollback.
- [x] 2.2 Make watch transfer and release conditional on current ownership. Move slow operations outside the shared table lock with reservation validation.
- [x] 2.3 Track subscribers within bounded demand and provide explicit failure or retry for displaced requests and unavailable workers.

## 3. Verify

- [x] 3.1 Extend directory_watcher, r5_regressions and c3_engine_concurrency_probes. Repeat in one process and verify owner release, no surviving handles and a subsequent notification for every newer watch.
