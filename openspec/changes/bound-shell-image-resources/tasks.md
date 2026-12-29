## 1. Reproduce and baseline

- [x] 1.1 Hold conversion while scrolling forward through thousands of unique keys. Track queued, active, pending and converted counts, bitmap bytes, GDI and USER handles.
- [x] 1.2 Delay extraction across repeated paints, same-path replacement, failed decode, device reset and close. Count duplicate resolutions and posts.

## 2. Implement

- [x] 2.1 Budget both image pipelines through completion. Evict abandoned handles safely and keep visible requests moving at capacity.
- [x] 2.2 Deduplicate active keys and coalesce ready signals. Handle failed delivery, cancellation, flush and shutdown with exactly one release per resource.
- [x] 2.3 Invalidate stale positive, negative and preview results on content changes without triggering cloud recall.

## 3. Verify

- [x] 3.1 Extend window_shell_handle_stability and file_ops_and_preview_integration with scroll, reverse scroll, replacement and placeholder cases.
- [x] 3.2 Repeat at multiple thumbnail sizes for several cache turnovers. Report handle plateau, peak pending bytes, hit rate and recovery after teardown.
