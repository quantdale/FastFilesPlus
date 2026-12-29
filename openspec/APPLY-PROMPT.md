# FastFiles+ implementation prompt

You are the implementation agent for FastFiles+ in this Windows Rust workspace. Work from the live OpenSpec checklists. Prioritize the [performance order](#performance-order) for the SpaceTide algorithm assignment. The earlier regression queue is included for dependency checks and full-backlog work.

- The [implementation review](IMPLEMENTATION-REVIEW.md) covers 27 regression and reliability findings in seven changes. Check live progress and the branch containing each fix.
- The [SpaceTide algorithm review](SPACETIDE-REVIEW.md#search-indexing-and-storage-algorithm-review) adds 25 performance and memory findings in eight changes, with 16 requirements, 34 scenarios and 56 unchecked tasks. They target indexed search, index construction and storage scans.

**Branch context.** The algorithm review used `main` at `628b4d1`. During review, `followups/apply-review-x5-s10` advanced to `8c7fbfc` in another worktree with changes for X5–X8, J5 and B5–B6, P5–P8 and Q5–Q9. The shared checklists marked those four changes complete while `main` still lacked the commits. Use `git worktree list`, `git branch -avv` and `git log --all --oneline` to reconcile the live target with the checklists before editing. Coordinate integration with the owner. Avoid duplicate implementations and edits to another agent’s worktree. The grouped count and MFT name clones were also present at `8c7fbfc`. No performance gain has been measured yet.

## Start here

1. Read the active workspace instructions, `D:\Documents\tryPython\AGENT_WORKSPACE_RULES.md`, `README.md` and `openspec/config.yaml`. Check `git status --short --branch`, `git rev-parse HEAD` and recent history. The plans were untracked in the review workspace. Confirm you can read them in this checkout before changing branches or creating a worktree. Locate evidence by symbol if the lines moved.
2. Run `openspec list --json` and `openspec validate --all --strict --no-interactive`. Resume an unblocked partial change in the assigned scope first. For performance work start with **narrow-compact-search-before-merging**, task 1.1. For the full backlog take the first pending, unowned regression change before the performance queue. Coordinate overlapping edits with other work. Skip completed tasks and avoid reopening the earlier checklists.
3. Use `/opsx:apply <change-name>` when available. From the repository root set the variable to the selected change name. The example starts the performance queue.

```powershell
$change = 'narrow-compact-search-before-merging'
openspec status --change $change --json
openspec instructions apply --change $change --json
```

4. Read the proposal, design, spec and tasks. Trace each finding on the live code and reproduce it with an isolated test before fixing it. Record counterexamples for disproved hypotheses and adjust the affected plan. Add regression coverage, implement and verify each pending task before checking it off. Leave the changes unarchived.

## Regression order

| Order | Design and evidence | Findings | Related implementation | Outcome |
| --- | --- | --- | --- | --- |
| 1 | [`guard-fallback-replacement-at-publish`](changes/guard-fallback-replacement-at-publish/design.md) | X5–X8 | 5e39fb6 | Check directory identity, named data, publication races and metadata outcomes. |
| 2 | [`preserve-reconciliation-across-restart`](changes/preserve-reconciliation-across-restart/design.md) | J5, B5–B6 | 1c43cf8, de0d430 | Recover interrupted reconciliation and reduce repeated merges under the shared lock. |
| 3 | [`publish-requested-directory-revisions`](changes/publish-requested-directory-revisions/design.md) | P5–P8 | 31af704 | Deliver omitted directories and close publication and waiter races. |
| 4 | [`settle-local-search-by-generation`](changes/settle-local-search-by-generation/design.md) | Q5–Q9 | 76e748d, 48721ba | Preserve terminal results, requested scope, correct top 500 and bounded scratch. |
| 5 | [`bound-folder-worker-lifetimes`](changes/bound-folder-worker-lifetimes/design.md) | R4–R7 | 92cc372, 76e748d | Settle missing workers and lost posts, avoid blocking close and duplicate UI sorting. |
| 6 | [`cap-retired-preview-and-image-work`](changes/cap-retired-preview-and-image-work/design.md) | H8–H11 | 5348c45, e774962 | Bound retired workers, recover reaper failure and enforce image budgets. |
| 7 | [`share-storage-trees-through-refresh`](changes/share-storage-trees-through-refresh/design.md) | S8–S10 | 9cd6aa0, 405f965, 628b4d1 | Avoid duplicate tree copies and classification work, recover failed ranking jobs. |

## Required regression checks

- **X5–X8** — Begin with a directory-owned stream, source directory substitution and missing destination. For X6, place a barrier after the final identity check. The existing hook fires too early. For X7, try independent stream edits on both sides of 4 MiB. Record what each provider permits. Never remove an unverified original or overwrite an unrelated occupant.
- **J5 and B5–B6** — Reopen the same database mid-recovery. Compare live and compact results with a clean rebuild. Use 16, 31, 46 and 91 spill runs. Show that an unrelated request completes while merge I/O is paused. Report cumulative bytes separately from peak scratch.
- **P5–P8** — Assert what clients can actually read after A → B → unchanged A. Gate both the oversize path and the last pending decision. Force multi-path failure and require all requesters to settle without another publish call.
- **Q5–Q9 and R4–R7** — Exercise a superseded final writer, a failed final wake, zero live workers and two blocked enumerators. Compare exact ordered IDs before and after fallback for folder-only and recursive scopes, custom ordering and 501+ hits. Record UI-thread comparator calls and search scratch independently of queued results.
- **H8–H11 and S8–S10** — Gate the oldest preview while later jobs finish. Inject cleanup and ranking startup failures. Sample worker, handle and retained tree counts before, during and after release. Exercise cancellation and category changes through the shell with both views holding the same tree.
- Read the [deeper SpaceTide comparison](SPACETIDE-REVIEW.md) for transfer, recovery and storage tests. Implement independently in Rust. Keep the deferred experiments in that comparison separate from the active performance work. Never import SpaceTide source, dependencies, binaries or assets.

## Performance order

For an assignment limited to search, indexing and storage performance, start with **narrow-compact-search-before-merging**, task 1.1. For the complete backlog, handle the preceding regression changes first. Complete the measurement correction in K6 before comparing compact-index memory, even if the representation change comes later.

| Priority | OpenSpec design | Findings | Evidence to collect |
| --- | --- | --- | --- |
| 1 | [`narrow-compact-search-before-merging`](changes/narrow-compact-search-before-merging/design.md) | M4–M6 | Grow unrelated postings while fixing local results. Compare siblings examined, merge bytes and p95. |
| 2 | [`filter-storage-link-candidates`](changes/filter-storage-link-candidates/design.md) | A7–A9 | Compare candidate screening with exact grouping on unique, colliding and alias-heavy IDs. |
| 3 | [`reduce-storage-snapshot-staging`](changes/reduce-storage-snapshot-staging/design.md) | U8–U10 | Measure unused directory capacity, queued prefixes and overlapping name buffers. |
| 4 | [`limit-compact-search-path-and-match-work`](changes/limit-compact-search-path-and-match-work/design.md) | M7–M9 | Hold K constant while growing distinct parents. Compare path bytes and expensive evaluations. |
| 5 | [`reduce-compact-freshness-query-cost`](changes/reduce-compact-freshness-query-cost/design.md) | I5–I7 | Count database steps and lock time. Inject incomplete reads before trying reuse. |
| 6 | [`reduce-mft-batch-copying`](changes/reduce-mft-batch-copying/design.md) | V4–V6 | Trace name allocations and frame copies end to end in V1 and V2. |
| 7 | [`avoid-redundant-storage-ordering`](changes/avoid-redundant-storage-ordering/design.md) | U11–U13 | Count wide-sort movement, duplicate heaps and cumulative intermediate rebuilds. |
| 8 | [`shrink-compact-index-topology`](changes/shrink-compact-index-topology/design.md) | K3–K6 | Correct K6 first. Compare directory-only navigation, construction scratch and cache reload. |

### Dependencies and acceptance for the performance work

1. **Establish clean baselines.** Read the [algorithm comparison](SPACETIDE-REVIEW.md) and the selected design, spec and tasks. Confirm hot paths on the current checkout. Use independent Rust fixtures. Do not copy SpaceTide code or adopt its constants as targets. Target one bottleneck at a time and retain an independent reference path in tests.
2. **Search M4–M9.** Extend `bench_track_a_search_and_cold_start` and the compact search oracles. Hold local results constant while growing unrelated postings. Hold K constant while growing distinct parents. Test repeated and unique basenames separately. Require exact ordered IDs, truncation, scope and cancellation, including exceptional folds, missing postings, mixed OR and case ties. Coordinate with Q5–Q9 where fallback behavior is involved.
3. **Indexing I5–I7, K3–K6 and V4–V6.** Resolve incomplete metadata reads before reusing counts. Preserve I1–I4, K1–K2, J5, B5–B6 and V1–V3. Measure database steps and foreground lock waits, cold build peak with a previous reader, cache reload and MFT allocations per accepted record. Compare both negotiated frame formats byte for byte on valid inputs. Test malformed tails, split failure and restart before accepting a faster path.
4. **Storage A7–A9 and U8–U13.** Start with exact identity accounting, then staging, then sorting and ranking. Coordinate with S8–S10 for shared tree ownership. Compare every charged path and coverage flag, preserve original UTF-16 units, exercise cancellation in a single wide directory and compare the final tree and every filtered leaderboard with exhaustive references. Use both a stalled consumer and a trickle of new directories. No incremental pruning or live MFT skipping is included.
5. **Measure the entire lifetime.** Count used and reserved bytes, worker scratch, queued data, nested allocations and distinct live generations. Sample peak private bytes and the post-release plateau separately. Correct the omissions in `estimate_compact_bytes` and supplement `estimate_storage_tree_bytes` for staging. Retain the pre-change reference measurements with the same accounting. Report cold and warm results separately on the same machine.
6. **Decide from evidence.** Before each trial, declare the primary metric, fixture sizes, memory ceiling, cancellation checkpoint bound and acceptable regression margin. Use paired release runs, repeated trials and deterministic work counters. Report sample counts, variation, median, p95 and absolute as well as relative deltas. Prefer the simplest variant with a repeatable material benefit on the target workload. Reject incorrect results, unexplained tail regressions or savings offset by larger peaks elsewhere. Keep experimental variants out of production if they do not earn adoption. Record negative evidence and leave unmet requirements open for revision. Never check off an unverified implementation.

**Excluded experiments.** Cross-query narrowing caches, final name deduplication, device-specific read queues, live MFT gap skipping and incremental storage refresh remain deferred. The requested memory work includes within-query reuse, compact topology and bounded staging.

## Earlier changes for regression coverage

The first three passes recorded 99 findings against `217244d`, `abd9afc` and `747eb00`, with N4–N5 checked against `31af704`. The following table is a reference for rerunning affected suites. Its order is historical.

| Order | OpenSpec change and design | Findings | Outcome |
| --- | --- | --- | --- |
| 1 | [`protect-file-transfer-and-history`](changes/protect-file-transfer-and-history/design.md) | F1–F3 | Prevent source loss after incomplete moves and stop redo from acting on the wrong file. |
| 2 | [`protect-fallback-destination-commits`](changes/protect-fallback-destination-commits/design.md) | X1–X4 | Protect prior destinations and all file data during long-path transfers. |
| 3 | [`recover-file-operation-delivery`](changes/recover-file-operation-delivery/design.md) | O1–O3 | Keep operation queues, rollback and history consistent across worker and message failures. |
| 4 | [`reserve-archive-outputs`](changes/reserve-archive-outputs/design.md) | A1–A3 | Prevent archive creation or cleanup from overwriting another operation’s output. |
| 5 | [`make-worker-completion-reliable`](changes/make-worker-completion-reliable/design.md) | W1–W2 | Make search and storage work finish safely after spawn failure or panic. |
| 6 | [`preserve-scan-retry-checkpoints`](changes/preserve-scan-retry-checkpoints/design.md) | V1–V3 | Keep failed MFT batches recoverable across retries and gate durable completion. |
| 7 | [`verify-background-crawl-completion`](changes/verify-background-crawl-completion/design.md) | C1–C3 | Keep the default folder crawler from reporting incomplete work as complete. |
| 8 | [`recover-journal-stream-failures`](changes/recover-journal-stream-failures/design.md) | J1–J4 | Keep journal liveness and durable replay positions truthful. |
| 9 | [`guard-compact-index-freshness`](changes/guard-compact-index-freshness/design.md) | I1–I4 | Keep new commits visible through rebuild, volume changes, shutdown and restart. |
| 10 | [`require-complete-compact-builds`](changes/require-complete-compact-builds/design.md) | K1–K2 | Accept only complete compact builds and control rebuild contention. |
| 11 | [`reconcile-degraded-index-updates`](changes/reconcile-degraded-index-updates/design.md) | B1–B2 | Reconcile folder crawls with fewer redundant index writes. |
| 12 | [`bound-reconciliation-memory`](changes/bound-reconciliation-memory/design.md) | B3–B4 | Limit reconciliation memory and writer stalls without weakening deletion safeguards. |
| 13 | [`align-indexed-search-results`](changes/align-indexed-search-results/design.md) | S1–S3 | Match ordered results and regex membership across compact and live search. |
| 14 | [`stream-cold-search-candidates`](changes/stream-cold-search-candidates/design.md) | M1–M3 | Bound cold search memory and keep cancellation responsive across all partitions. |
| 15 | [`bound-ui-transport-backpressure`](changes/bound-ui-transport-backpressure/design.md) | L1–L3 | Bound pipe backlog and retire failed connections promptly. |
| 16 | [`fence-reconnected-client-sessions`](changes/fence-reconnected-client-sessions/design.md) | N1–N5 | Keep outgoing frames and pending callbacks bound to the connection that accepted them. |
| 17 | [`refresh-indexed-directory-snapshots`](changes/refresh-indexed-directory-snapshots/design.md) | D1–D3 | Keep open folder listings consistent with their current source. |
| 18 | [`retire-directory-workers-and-watches`](changes/retire-directory-workers-and-watches/design.md) | Z1–Z4 | Retire directory watches, subscriptions and server callbacks safely across shutdown. |
| 19 | [`correct-folder-aggregate-delivery`](changes/correct-folder-aggregate-delivery/design.md) | G1–G3 | Report folder totals accurately without blocking interactive requests. |
| 20 | [`bound-aggregate-subscribers`](changes/bound-aggregate-subscribers/design.md) | Y1–Y3 | Bound folder aggregate subscribers and prevent stale or lost replies. |
| 21 | [`bound-directory-snapshot-publishing`](changes/bound-directory-snapshot-publishing/design.md) | P1–P4 | Publish current directory generations within predictable resource limits. |
| 22 | [`keep-folder-refresh-interactive`](changes/keep-folder-refresh-interactive/design.md) | R1–R3 | Preserve folder interaction while listings change. |
| 23 | [`isolate-pane-search-requests`](changes/isolate-pane-search-requests/design.md) | Q1–Q4 | Deliver independent and correctly scoped results to each search pane. |
| 24 | [`tie-preview-results-to-window-lifetime`](changes/tie-preview-results-to-window-lifetime/design.md) | H4–H7 | Bind preview and status deliveries to live windows and current selections. |
| 25 | [`bound-shell-image-resources`](changes/bound-shell-image-resources/design.md) | H1–H3 | Bound native image ownership and refresh replaced content. |
| 26 | [`bound-storage-scan-updates`](changes/bound-storage-scan-updates/design.md) | U1–U3 | Bound queued tree memory and duplicate work while keeping both storage views current. |
| 27 | [`report-storage-coverage-and-hard-links`](changes/report-storage-coverage-and-hard-links/design.md) | A4–A6 | Distinguish partial listings, estimated allocation and shared file storage. |
| 28 | [`keep-storage-rendering-cancellable`](changes/keep-storage-rendering-cancellable/design.md) | U4–U7 | Keep scan replacement and treemap rendering responsive within a pixel budget. |
| 29 | [`reduce-automation-tree-work`](changes/reduce-automation-tree-work/design.md) | T1–T3 | Keep accessibility focus correct and navigation efficient in large lists. |
| 30 | [`honor-settings-and-save-outcomes`](changes/honor-settings-and-save-outcomes/design.md) | E1–E2 | Persist settings deliberately and honor saved preferences. |
| 31 | [`rank-storage-results-per-filter`](changes/rank-storage-results-per-filter/design.md) | S4–S7 | Rank storage rows over the selected category and size metric before limiting results. |

## Dependencies and evidence

- **File integrity.** Reuse F’s source verification and per-root history for X and O. Exercise cancellation, disk-full, staged rollback and a changed destination before source cleanup. Record final paths, payloads and history for every root.
- **Indexing.** V and C establish scan coverage. J handles journal replay. I and K protect compact freshness and build integrity. B1–B2 reconcile a completed walk. B3–B4 must preserve those guarantees as the sweep yields between chunks. Compare both search paths after each visible commit and after restart.
- **Requests and shutdown.** L bounds transport. N fences reconnects and orders P4 decode notifications, D and Z control directory ownership, G and Y cover aggregates and P controls mapping publication. Test an old worker resuming after a new owner is installed. Verify all pending outcomes, weak references, native handles and workers before process exit.
- **Search and preview.** W provides worker failure handling. S1–S3 define engine order, M bounds evaluation and Q owns per-pane requests. R controls folder refresh. H4–H7 handle window lifetime separately from H1–H3 image caches. Exercise these with T accessibility clients attached and detached.
- **Storage.** U1–U3 cover existing delivery. A4–A6 establish coverage and allocation semantics. U4–U7 control retirement and rendering. S4–S7 use those semantics plus E’s committed categories. Re-run Q after E changes defaults.
- These are static findings. Reproduce bugs and measure performance hypotheses before changing production code. If current behavior contradicts a finding, record the counterexample, update the affected plan and continue. Never claim a speedup from source inspection. Preserve existing fixes and rerun their focused tests after touching shared code.
- Use disposable fixtures in your own session area. Simulate failure boundaries, service frames, recycle identities and cross-volume paths. Do not test destructive behavior on user data, modify live service installations or deploy binaries. Preserve the three-process split, privilege checks, UI/store isolation, safe-core boundaries, existing wire formats and non-elevated mode.
- Prefer barriers, injected errors and fake clocks for races. Use watchdogs to detect hangs in isolated tests. For file operations assert sentinel contents and actual undo targets. For indexing compare committed identities through restart. For search compare **ordered IDs and truncation** against exhaustive evaluation. A nonempty result is insufficient.

## Performance evidence to capture

Take the baseline before the first change affecting each workload. Record revision, build profile, fixture size, warmup, trial count, median and p95 on the same machine. Use deterministic operation counts for regression tests and repeated release measurements for timing. Keep correctness checks enabled. Report any trade-off in peak memory, latency or result completeness.

| Workload | Test conditions | Evidence |
| --- | --- | --- |
| Fallback transfers | Many tiny files, files around 4 MiB, a named stream and interrupted replacement. | Bytes verified and reread, CPU, buffer allocations, throughput, intact sentinels and recovery paths. |
| Cold search and reconciliation | Increase cold rows with a fixed result limit, pause an uneven partition, then sweep unchanged and mass-deletion volumes. | Live records, SQL reads, peak resident and temporary bytes, writer wait, cancellation work and ordered result equality. |
| Ownership races | Delay a former writer, cancel the last subscriber, reverse watch registration and repeat shutdown in-process. | Exactly-once settlement, bounded waiters, dropped payloads, native handles and released owners. |
| Storage rendering | Mix aliases, partial enumeration, sparse sizes and rare categories. Resize during final rollup and fail a terminal wake. | Oracle rankings, allocation coverage, CPU and texture bytes, retained generations and p95 input delay. |
| Indexing and search | Replay 0%, 1% and 100% changed rows, then pause a cold build during a query and commit. | Term updates, WAL growth, compact builds, lock waits, peak RSS, ordered IDs and restart equality. |
| Directory browsing | Repeat 100 requests, then change one deep path on five populated volumes. Include a mapping near its byte limit. | Counts and exports, bytes encoded and retained, decode latency, generation order and unchanged pane resets. |
| UI and accessibility | Filter and sort 50,000 rows, change selection and walk siblings in both directions. | Input delay, allocations, full-list scans, descriptor copies, actual focus and event delivery. |
| Search and transport | Interleave two panes and 501+ matches, pause a pipe consumer, then disconnect and reconnect. | First and final result latency, callback balance, queue bytes, state age, cancellation and retained handles. |
| Images and storage | Scroll past unconsumed images and throttle progressive scan delivery separately. | Pending native handles, bitmap bytes, duplicate extraction, retained trees, visible item latency and recovery on close. |

## Verification and handoff

Run the focused suites in each checklist. Extend existing harnesses where they omit a scenario. Use the repository's release-test commands.

```powershell
cargo test --profile release-test --features ff-setup/release-test,ff-ipc/ipc-testing -p ff-engine --test perf_campaign_bench -- --ignored --nocapture --test-threads=1
cargo test --profile release-test --features ff-setup/release-test -p ff-ui --test perf_ui_bench -- --ignored --nocapture --test-threads=1
```

At `628b4d1`, `crates/ff-ui/tests/perf_ui_bench.rs` already includes `bench_ui_scanner_stalled_consumer` (196), `bench_ui_folder_refresh_filter_sort_and_summaries` (441), `bench_u4_u7_storage_rendering_and_lifetime` (826) and `bench_s4_s7_ranking_accuracy_and_perf` (1067). Extend those cases where useful. The scanner slot alone cannot measure copies retained by the cache and both views. Include real shell cancellation, late classification, a failed worker and a stalled consumer. Record median and tail latency, peak private bytes and distinct shared payloads. Preserve result equality and explain material regressions.

After each change run `openspec validate $change --strict --no-interactive` and recheck apply progress. Finish with the workspace checks.

```powershell
.\dev.ps1 check
.\dev.ps1 test
openspec validate --all --strict --no-interactive
git diff --check
git status --short --branch
git log --branches --not --remotes --oneline
```

Distinguish prior completions from work you performed. Return a change-by-change summary with test outcomes, measured deltas, unresolved findings and any unpushed commits. Report blocked tests precisely. Save logs and the required session note outside the repository in the designated session directory. If work is interrupted, identify the next unchecked task and any active assumptions so another agent can resume.
