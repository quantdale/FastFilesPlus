## 1. Reproduce and baseline

- [x] 1.1 Force zero loader capacity, a missing filter, worker panic, delayed dispatch and failed posts for R4–R5. Capture loading and outstanding retained listings.
- [x] 1.2 For R6–R7 hold two enumerators behind a gate across close. Profile a custom-sorted 50,000-row load and filter including signature work.

## 2. Implement

- [x] 2.1 Account for live capacity per lane and settle refused, abandoned and failed jobs. Coordinate search exits with Q5–Q6.
- [x] 2.2 Bound completion storage and implement independent wake recovery. Close admission before nonblocking, capacity-limited retirement.
- [x] 2.3 Prepare the configured order and signature off-thread. Revalidate request, settings and listing source on the UI thread.

## 3. Verify

- [x] 3.1 Assert responsive close before gate release, bounded replacement capacity, no stale HWND callbacks and eventual cleanup. Check filter and load failures separately.
- [x] 3.2 Compare ordering, selection, scroll, focus and signature to a synchronous oracle. Count comparator and signature work on the UI thread and rerun R, Q, E and T.
