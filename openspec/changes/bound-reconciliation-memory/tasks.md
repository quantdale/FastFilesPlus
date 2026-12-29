## 1. Reproduce and baseline

- [x] 1.1 Profile identical, 1% deleted and mass-deletion passes on one and two volumes. Record seen-set, ID vector, removal and committed-ID peaks plus mutex hold times.
- [x] 1.2 Pause between committed chunks and compare compact, live and projection results. Inject enumeration failure and second-chunk rollback.

## 2. Implement

- [x] 2.1 Bound discovery and removal scratch while retaining confirmed coverage for unchanged rows. Account for temporary storage and spill cleanup.
- [x] 2.2 Fence staged work by pass, configuration and newer mutations. Synchronize query eligibility and projection with committed chunks and yield between bounded units.

## 3. Verify

- [x] 3.1 Extend reconciliation tests in engine_smoke, r5_regressions and crawler tests. Verify no removal on unproven coverage, no loss of concurrent entries and correct recovery after restart.
- [x] 3.2 Report peak RSS, WAL bytes, time under lock and competing query and writer p95. Check the no-op term maintenance baseline from B2.
