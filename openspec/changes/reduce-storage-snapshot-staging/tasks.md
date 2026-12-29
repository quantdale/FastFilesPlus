## 1. Reproduce and baseline

- [ ] 1.1 Measure U8–U10 capacities for 100,000 one-entry directories, one high-fanout directory under a long prefix, empty folders and a mixed production-shaped fixture.
- [ ] 1.2 Account for raw directory blocks, worker scratch, outstanding path buffers, progressive and final trees and stalled readers in one peak timeline.

## 2. Implement and compare candidates

- [ ] 2.1 Separate reusable enumeration scratch from tightly stored completed directory data on both enumeration routes.
- [ ] 2.2 Share queued path prefixes or limit frontier expansion with explicit backpressure. Preserve work stealing, cancellation and no-follow behavior.
- [ ] 2.3 Evaluate immutable name blocks or lossless narrow and wide storage. Check representation limits and propagate partial or failure status.

## 3. Verify and decide

- [ ] 3.1 Verify exact UTF-16 units, paths, counts, coverage and name ordering under cancellation, reduced offset limits, reader retention and worker reuse. Rerun A, U and S8–S10.
- [ ] 3.2 Report staging slack, frontier bytes, allocations, peak private bytes, time to first preview and final throughput. Check memory recovery after release.
