## 1. Reproduce and baseline

- [x] 1.1 Inject failed seed, middle and tail batches, completion failure, root denial and a partial page read in a synthetic crawler harness.
- [x] 1.2 Force overlapping shallow and deep walks with zero and wide IDs. Reverse enumeration order on refresh and inspect reconstructed paths.

## 2. Implement

- [x] 2.1 Replace boolean traversal success with explicit outcomes and route all batch writes through checked handling, including pause flushes.
- [x] 2.2 Separate seen directories from durable coverage. Retry missing work, bound delays, retain committed rows and gate final publication on the completion write.
- [x] 2.3 Keep fallback identities consistent across walks and parents or report partial coverage on unsupported inputs.

## 3. Verify

- [x] 3.1 Test pause, settings change, privilege takeover, inaccessible children and depth-four traversal. Assert write counts and scheduling on a fake clock.
- [x] 3.2 Run `cargo test -p ff-engine background_crawler` and the background volume crawler probes in `c3_engine_concurrency_probes`.
