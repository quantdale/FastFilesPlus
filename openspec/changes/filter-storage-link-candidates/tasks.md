## 1. Reproduce and baseline

- [ ] 1.1 Baseline A7–A8 at 0%, 1% and 50% aliases with narrow, wide, cross-volume, uncertain and deliberately colliding identities. Count staging and map capacities together.
- [ ] 1.2 For A9 profile repeated Unicode paths at increasing depth with a known allocation found only on a later alias.

## 2. Implement and compare candidates

- [ ] 2.1 Implement bounded candidate screening with exact comparison of every possible group including its first member and an exact saturation fallback.
- [ ] 2.2 Size identity state by actual candidate widths and avoid duplicate pending storage where ownership permits.
- [ ] 2.3 Reuse path comparison scratch while preserving original tie behavior, cancellation and measured versus estimated accounting.

## 3. Verify and decide

- [ ] 3.1 Compare every path, winning owner, alias, allocated byte and coverage flag to the exact map in several traversal orders. Include alias removal and cancelled rollup. Rerun A4–A6.
- [ ] 3.2 Report live identity bytes, grouping CPU, false candidate rate, path allocations, snapshot cost and cancellation work. Reject memory savings that depend on incorrect grouping.
