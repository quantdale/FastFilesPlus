## 1. Reproduce and baseline

- [x] 1.1 For J5 interrupt journal replacement recovery after invalidation, a partial cursor, a deletion chunk and completion failure. Restart with the same disposable database.
- [x] 1.2 For B5–B6 force unique 16, 31, 46 and 91-run inputs with a small scratch budget. Pause a merge while requesting unrelated foreground work.

## 2. Implement

- [x] 2.1 Persist and restore recovery intent through authoritative sweep completion, handle ambiguous older metadata and preserve ordinary checkpoint resume.
- [x] 2.2 Move spill and merge work out of the shared lock with bounded admission and ordered, generation-checked completion before removal.
- [x] 2.3 Limit repeated prefix rewrites and record cumulative read and write bytes, scratch high water, resident bytes and open readers.

## 3. Verify

- [x] 3.1 Compare live and compact results with a clean rebuild after each restart. Inject duplicate IDs, scratch failure, supersession, volume replacement and rule edits. Rerun V, J and B.
- [x] 3.2 Prove foreground progress before the barrier releases. Report per-record I/O growth, peak resources and p95 lock waits at each scale.
