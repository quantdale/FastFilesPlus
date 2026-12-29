## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- U4 · High, race. `crates/ff-ui/src/features/parallel_storage_scanner.rs:255–279` drops the pending event on failed wake. `crates/ff-ui/src/shell/window_shell.rs:2171–2188` ignores the return. A failed final post has no next update to wake the UI. At 6035–6085 the display can also keep an earlier cached intermediate tree after a terminal failure.

- U5 · Responsiveness. `crates/ff-ui/src/shell/window_shell.rs:2128–2134,4546–4549` joins the scan before replacement or shutdown. `crates/ff-ui/src/features/parallel_storage_scanner.rs:787–821,867–868,1782–1799,1860–1869` bypasses cancellation in final construction and takes cancellation state before the build. A late cancellation can block input and yield Completed even for a cancelled attempt.

- U6 · CPU and memory. `crates/ff-ui/src/features/disk_map_view.rs:501–536,568–605` runs layout, CPU rasterization and upload during paint. Independent 16384 dimension caps permit 1 GiB of raw BGRA scratch at the limit, before GPU resources. Actual usage remains unmeasured. Upload failure leaves no bitmap and can trigger another full bake on repaint.

- U7 · Medium. `crates/ff-ui/src/features/disk_map_view.rs:425–450` resets zoom, selection and expansion on each tree. `crates/ff-ui/src/shell/window_shell.rs:6049–6066` installs progressive revisions this way. Node indices can move as siblings change rank, so retaining raw offsets would retarget interaction.

## Goals / Non-Goals

Keep U1–U3 delivery coalescing and one displayed scope. No hard thread termination. Keep GPU and window access on their owning threads.

## Decisions

1. Retain a small terminal outcome independently of the tree, with bounded retry or a UI polling fallback. Close old delivery before starting another revision. Settle late cancellation before publishing success.

2. Replace foreground joins with bounded teardown and pending replacement. Check cancellation in final copy, rollup and layout. Use a stalled-provider fixture to bound retired jobs without assuming every driver cancels immediately.

3. Budget width times height and retained buffers together. Compute latest-only CPU geometry and pixels off-thread. Install hit geometry and image atomically for the current scope, metric, dimensions and device. Degrade resolution and back off on allocation failure.

4. Restore zoom, selection and expansion by verified identity or valid ancestry across same-scope updates. Reset on explicit scope changes and invalidate removed targets.

## Risks / Trade-offs

Background baking can retain multiple large trees → measure total retained generations, CPU scratch, texture memory and cancellation-to-release time during resize and navigation.
