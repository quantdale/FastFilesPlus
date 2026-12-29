## 1. Reproduce and baseline

- [x] 1.1 Reproduce P5 with an A → B → unchanged A sequence under a tight mapping. Include repeated visible hits, two competing clients and warmup rows.
- [x] 1.2 For P6–P8 gate before oversize mutation and at final gate handoff. Force both publication attempts to fail for multiple outstanding paths.

## 2. Implement

- [x] 2.1 Track committed membership and unmet demand separately from cached content revisions. Preserve cheap no-op publication for satisfied hits.
- [x] 2.2 Fence oversize mutations and notifications by captured inputs and make the rerun decision and gate release atomic with correct panic cleanup.
- [x] 2.3 Provide a bounded outcome to every affected current request on failure and avoid duplicate stale-owner errors.

## 3. Verify

- [x] 3.1 Assert actual client-visible paths, errors and waiter completion without a third request. Exercise retry exhaustion and reconnect. Rerun D, N, P and Z.
- [x] 3.2 Record encoded bytes, volume exports and publication counts under alternating and repeated visible requests. Check quiescence after demand stops.
