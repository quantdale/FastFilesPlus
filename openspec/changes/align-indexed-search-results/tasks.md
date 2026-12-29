## 1. Reproduce and baseline

- [x] 1.1 Build a deterministic exhaustive comparator oracle and assert ordered volume/file IDs, status and truncation across seven sort fields, two directions and limits 1, 2 and 200.
- [x] 1.2 Add independent regex checks for extended-mode comments, nested classes, escaped punctuation, quantifiers, negation and Unicode. Record baseline timings.

## 2. Implement

- [x] 2.1 Unify match tiers and sort semantics, including folder ordering, known allocation and stable tie breaks. Update both candidate sources and their preselection cutoffs.
- [x] 2.2 Make uncertain regex patterns bypass unsafe mandatory-term extraction at matcher, mask and posting stages.
- [x] 2.3 Reuse tested comparison and evaluation logic across serial and worker paths, retaining cheap numeric comparisons and lazy folder lookup where valid.

## 3. Verify

- [x] 3.1 Exercise postings and full scans at 8,191, 8,192 and larger counts, with enough hits to force local pruning. Compare cold compact, dirty live and refreshed results.
- [x] 3.2 Run `cargo test -p ff-search`, compact search unit and integration tests, and release-test track A. Report p50, p95 and peak memory for broad, selective and folder-dependent queries.
