## 1. Reproduce and baseline

- [x] 1.1 Cache shallow and deep indexed directories, then rename, delete and disable without explicitly reopening them. Decode published rows and statuses.
- [x] 1.2 Place barriers between insertion, registration, release and callback. Exercise 33 distinct watches and failed enumeration with and without overflow.

## 2. Implement

- [x] 2.1 Version indexed entries against current coverage and refresh or invalidate affected retained paths before export.
- [x] 2.2 Publish failed listings without actionable stale rows. Make the shell respect terminal status and allow retry.
- [x] 2.3 Fence registrations and callbacks per owner. Retire obsolete watches outside locks and handle lost coverage on eviction.

## 3. Verify

- [x] 3.1 Extend r5_regressions and c3_engine_concurrency_probes with release races, degraded-to-indexed transitions and an unaffected second path. Assert handle recovery and convergence after a quiet period.
- [x] 3.2 Verify shell selection and commands on a denied or missing directory, then restore access and compare against a fresh enumeration.
