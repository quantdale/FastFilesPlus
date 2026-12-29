## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- H1 · High under churn. `crates/ff-ui/src/shell/thumbnail_cache.rs:239–304,433–490` bounds queued work and converted images. Completed HBITMAPs live separately until a later lookup. `crates/ff-ui/src/shell/icon_cache.rs:129–175,262–298` also queues and retains HICONs. Ready messages trigger repaint (`crates/ff-ui/src/shell/window_shell.rs:5495`), which need never request scrolled-away keys (`crates/ff-ui/src/shell/file_list_view.rs:2779–2805`).

- H2 · Performance. Both workers remove a queued key before resolution. Prefetch checks queued and ready keys without excluding the currently resolving key. Repaints can admit duplicate extraction and each completed image can prompt more painting.

- H3 · Medium. `crates/ff-ui/src/shell/thumbnail_cache.rs:227–229,250–252,299–344` keys on size and path and remembers failures. `crates/ff-ui/src/shell/window_shell.rs:3294` and `crates/ff-ui/src/shell/inspector_pane.rs:254–273` rely on path for preview identity. External replacement at the same path can leave obsolete pixels or suppress retry.

## Goals / Non-Goals

Keep native extraction off the UI thread, device-bound conversion on it and existing cloud recall protections intact.

## Decisions

1. Budget pending handles by count and bitmap bytes as well as converted images and queued requests. Evict stale viewport work first. A converted-cache limit alone never sees abandoned handles.

2. Keep one owner per key through extraction, conversion and cancellation. Use a coalesced ready signal with a lost-wakeup check. Release both successful and discarded native results exactly once.

3. Include file identity and a content revision where available. Invalidate successes, negative entries and preview delivery on replacement, flush or device loss. Avoid extra synchronous metadata reads per paint.

## Risks / Trade-offs

Aggressive eviction can cause repeated extraction → measure hit rates on reverse scroll, reserve space for visible items and avoid blocking release on the paint thread.
