## 1. Reproduce and baseline

- [ ] 1.1 Correct K6 accounting before measuring. Include all arrays, nested storage, spare capacity, build scratch and simultaneous generations without double-counting shared data.
- [ ] 1.2 Capture K3–K5 baselines on file-heavy, directory-heavy and irregular trees. Record cache bytes, build high water and query throughput.

## 2. Implement and compare candidates

- [ ] 2.1 Evaluate directory-only child offsets and subtree ends with a shared rank map. Keep equivalent behavior for nonstandard parents and dense inputs.
- [ ] 2.2 Reduce overlapping count and write arrays during finalization. Audit cache save and load and reject incompatible layouts safely.
- [ ] 2.3 Gate a separate hot and cold metadata experiment on measured memory traffic. Retain the current row when random access or peak conversion costs outweigh savings.

## 3. Verify and decide

- [ ] 3.1 Compare every child range, descendant interval, path, identity and ordered query result before and after reload. Inject capacity failure and corruption. Rerun K1–K2 and the scope suite.
- [ ] 3.2 Report measured bytes per row, total resident and peak private bytes, build time, old-reader lifetime and p95 by sort and query type for each variant.
