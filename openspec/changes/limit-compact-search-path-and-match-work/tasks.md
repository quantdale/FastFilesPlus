## 1. Reproduce and baseline

- [ ] 1.1 Measure M7–M8 with one hit per distinct parent, many siblings, long common prefixes and deep Unicode chains in both sort directions at K=1, 50 and 500.
- [ ] 1.2 For M9 compare repeated build trees, all-unique names and a high-collision sample. Count actual regex evaluations after current prefilters.

## 2. Implement and compare candidates

- [ ] 2.1 Compare paths with reusable scratch against the cutoff and bound parent, ancestor and metric caches across all partitions.
- [ ] 2.2 Avoid redundant owned folder and name copies for compatible predicates. Reuse only parent-invariant computations.
- [ ] 2.3 Trial a capped exact-name expression cache within a query. Bypass unprofitable samples and isolate worker state.

## 3. Verify and decide

- [ ] 3.1 Check full order, ties, OR, path-dependent branches, negation, cancellation and truncation against the canonical matcher across serial and parallel thresholds.
- [ ] 3.2 Report peak allocated bytes, path constructions, regex calls and p95. Reject losing variants individually and check all scratch is released after cancellation.
