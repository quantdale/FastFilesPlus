## 1. Reproduce and baseline

- [x] 1.1 Use barriers and a small candidate limit to reproduce contention and exhaustion. Include a pre-existing sentinel, failed ZIP validation and cancellation after the first write.
- [x] 1.2 Add fixtures for duplicate and case-equivalent names, file/directory collisions, repeated directory headers and output beneath a selected folder.

## 2. Implement

- [x] 2.1 Introduce one exclusive output reservation flow for files and directories. Keep suffix numbering and distinguish collisions from other errors.
- [x] 2.2 Route every extractor and ZIP finalization through ownership-aware cleanup. Avoid truncating member creation and preserve original failure details.
- [x] 2.3 Reject source/output overlap before opening the writer and keep junction traversal bounded.

## 3. Verify

- [x] 3.1 Run `cargo test -p ff-ui --test c4_storage_archive_cloud_edge_cases` and `cargo test -p ff-ui --test storage_and_archive_integration` plus archive unit tests. Check all sentinels and round trips.
