## 1. Reproduce and baseline

- [x] 1.1 Replay unrelated and same-folder generations during rename, multiselect and scrolling in both panes. Record replacement count and affected identities.
- [x] 1.2 Use a delayed enumerator and 50,000-row list. Count full clones, row constructions, summary scans and input delays for rapid filtering, sorting and repaint.

## 2. Implement

- [x] 2.1 Separate navigation from same-folder updates. Preserve interaction state by surviving identity and refresh inspector, status, commands and automation together.
- [x] 2.2 Move slow fallback reads and large filtering off the UI thread with bounded admission and generation checks. Avoid constructing rejected display rows.
- [x] 2.3 Eliminate redundant sort copies and maintain summary data for repeated reads. Compare totals with a recomputation after each mutation.

## 3. Verify

- [x] 3.1 Run uia_and_window_shell_integration and the UI performance fixture. Assert zero unchanged-pane resets, no edit retargeting and no late updates after tab close.
- [x] 3.2 Report p50 and p95 input delay, allocations and full-list work across cold, warm and disconnected runs.
