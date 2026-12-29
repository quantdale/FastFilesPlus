# SpaceTide comparison for FastFiles+

**Recommendation.** For search latency start with scope-first candidate selection. For storage memory start with hard-link screening and tiny directory staging. Keep the earlier file-safety fixes ahead of throughput changes in the full handoff.

Reviewed the local snapshot at `D:\Downloads\SpaceTide-main\SpaceTide-main`. The newest entry in `CHANGELOG.md` is 1.5.4. The directory has no Git metadata, so the exact revision is unknown. Paths below are relative to `src/Spacetide/`. The local `LICENSE.md` identifies FSL-1.1-MIT. Use the behavioral observations and independent Rust fixtures. No SpaceTide code, dependencies, binaries, assets or benchmark figures were imported. The comparison requires no SpaceTide installation.

## Search, indexing and storage algorithm review

Compared the local sources with FastFiles+ `628b4d1`. The eight [new OpenSpec changes](APPLY-PROMPT.md#performance-order) cover 25 observations. They include measurable bottleneck hypotheses, representation trade-offs and correctness checks. This is a static comparison. No benchmark from one product predicts the performance of the other.

### What to try first

| Priority | Design and source evidence | IDs | Deciding measurement |
| --- | --- | --- | --- |
| 1 | [`narrow-compact-search-before-merging`](changes/narrow-compact-search-before-merging/design.md) | M4–M6 | Grow unrelated postings while fixing local results. Compare siblings examined, merge bytes and p95. |
| 2 | [`filter-storage-link-candidates`](changes/filter-storage-link-candidates/design.md) | A7–A9 | Compare candidate screening with exact grouping on unique, colliding and alias-heavy IDs. |
| 3 | [`reduce-storage-snapshot-staging`](changes/reduce-storage-snapshot-staging/design.md) | U8–U10 | Measure unused directory capacity, queued prefixes and overlapping name buffers. |
| 4 | [`limit-compact-search-path-and-match-work`](changes/limit-compact-search-path-and-match-work/design.md) | M7–M9 | Hold K constant while growing distinct parents. Compare path bytes and expensive evaluations. |
| 5 | [`reduce-compact-freshness-query-cost`](changes/reduce-compact-freshness-query-cost/design.md) | I5–I7 | Count database steps and lock time. Inject incomplete reads before trying reuse. |
| 6 | [`reduce-mft-batch-copying`](changes/reduce-mft-batch-copying/design.md) | V4–V6 | Trace name allocations and frame copies end to end in V1 and V2. |
| 7 | [`avoid-redundant-storage-ordering`](changes/avoid-redundant-storage-ordering/design.md) | U11–U13 | Count wide-sort movement, duplicate heaps and cumulative intermediate rebuilds. |
| 8 | [`shrink-compact-index-topology`](changes/shrink-compact-index-topology/design.md) | K3–K6 | Correct K6 first. Compare directory-only navigation, construction scratch and cache reload. |

### Search

**Make the eligible set smaller before allocating results.** `Core/FileTree.cs:2015–2024` counts examined siblings and `Core/FileTree.Lookup.cs:8–64` builds a lookup only for repeated work on a wide directory. Its insertion order preserves the first equivalent match. `Core/NameSearch.cs:336–344` selects scoped input before scanning. FastFiles+ already has direct children and depth-first subtree intervals. Resolve hot scopes against the current immutable generation, then slice each posting by the known interval before merging. Keep a plain scoped scan for uncertain filters. A tiny subtree in a huge volume should have search scratch proportional to the local work, subject to a fixed budget.

**Retain paths only where they help.** `Core/NameSearch.Ordering.cs:370–425` compares a candidate parent in scratch against the current cutoff and can discard a strictly losing folder. FastFiles+ uses ordinal ties and has distinct relevance metadata. Reuse the principle with those semantics. Include reverse order, equivalent names under different parents and deeply nested near-ties. Measure the sum of retained path bytes across workers. A top-500 result cap does not bound this quantity.

**Reuse exact repeated basenames within a query.** `Core/NameSearch.Matching.cs:138–169,178–208` samples recurrence before admitting a table and verifies name equality after a hit. FastFiles+ already has worker-private expression evaluators. Start with a small representative-ID cache on expensive regex paths. Never reuse a match for metadata, visibility, parent filters or final rank. The earlier cross-query cache idea below remains deferred. It needs stronger invalidation and complete prior results.

### Indexing

**Separate directory metadata from file rows.** `Core/CompactArrays.cs:834–899` maps directory membership bits to dense slots by counting preceding set bits. FastFiles+ needs direct-child ranges and descendant intervals. These can share one membership map. Dense cases and irregular parent graphs need a correct fallback. Preserve the compact cache format through conversion or an explicitly versioned rebuild. Test the layout with old readers pinned during refresh.

**Pay for copying once per useful boundary.** `Core/Scanning/NtfsMftScanner.Parsing.cs:151–170,210–250` works with reusable name buffers and reserves output as a batch. FastFiles+ deliberately separates the service from the engine. Its opportunity is in transient name ownership on either side of the pipe. Measure parsing, V1 downgrade, V2 framing, receive and store conversion separately. Avoid tying borrowed names to an I/O buffer after its next use.

**Treat counts as evidence only when complete.** `Core/ScanCache.Sources.cs:54–77,90–121` records source identity and validates it before reuse. FastFiles+ has a separate SQLite authority. Profile repeated grouped counts and distinguish failed reads from empty data before testing snapshot-local reuse. A transactionally maintained count would add write overhead and migration work. Try it only if the simpler approach leaves a measured bottleneck.

### Storage

**Use a cheap negative screen before exact hard-link grouping.** `Core/Scanning/DirectoryScanner.cs:798–875,897–914` marks repeated buckets before full identity comparison and reuses path scratch for tie resolution. Use the complete FastFiles+ identity including volume and high half. Revisit the first member of every repeated bucket. Bucket collisions can increase work but must never change a byte total. A maliciously skewed or simply unlucky input should fall back to exact processing within the resource policy.

**Separate worker buffers, retained directories and the next snapshot.** `Core/Scanning/DirectoryScanner.cs:37–39,60–81,512–514,578–602` uses worker buffers, reserved ranges and a bounded set of shared parents. `Core/TreeBuilder.cs:26–28,155–185` uses two lossless name widths. Start in Rust with tight finished blocks and shared immutable path prefixes. Only trial packed names if simultaneous name pools still dominate. Test both enumeration paths, retained snapshots and exact UTF-16 units. Relative handle opens have provider-specific semantics and are optional.

**Sort less data and reuse compatible rankings.** `Core/FileTree.cs:2137–2159,2235–2255` orders IDs, skips invariant size digits and avoids work on ordered input. `Core/FileTree.cs:762–765` groups independent totals by depth. FastFiles+ currently moves 64-byte nodes and repairs descendants. Test ordered checks or bounded index permutations before adding more workers. Equal size alone cannot settle directory priority and name-offset ties. A completed ranking may serve the initial view only when all of its eligibility and comparison rules agree.

### Two sizing examples

| Fixture | Current element or capacity cost | Candidate comparison |
| --- | --- | --- |
| 1,000,000 compact records with 100,000 directories | Two u32 arrays, N subtree ends and N+1 offsets, occupy 8,000,004 bytes. | A 16-byte rank block per 64 records plus two directory arrays would occupy 1,050,004 bytes before overhead. The modeled difference is 6,950,000 bytes. Child IDs and every other index component are excluded. |
| 100,000 nonempty directories each with one 12-unit name | Reserving 256 UTF-16 units per directory implies at least 51,200,000 capacity bytes for 2,400,000 used bytes. | At least 48,800,000 capacity bytes are unused in those name vectors alone. A tighter layout still has block, allocator and worker costs. This excludes the separate 16-entry reservation. |

These are arithmetic models of selected allocations. Report actual peak private bytes, retained capacity and live allocations independently. `ff-engine/tests/perf_campaign_bench.rs:234–245` omits some compact arrays. `ff-ui/tests/perf_ui_bench.rs:184–189` estimates selected tree buffers and misses scanner staging. Correct those blind spots before comparing layouts.

### Further idea to keep outside the active work

`Core/Scanning/NtfsMftScanner.Reading.cs:143–158,293–358` plans aligned windows from MFT occupancy and coalesces across small gaps. This is distinct from tuning queue depth. FastFiles+ `ff-indexsvc/src/volume_scanner.rs:651–684,705–784` reads validated extents. Skipping a window requires reliable occupancy evidence across journal changes, split runs, restarts and errors. Incorrect omission could later authorize deletion during reconciliation. Defer skipping live reads. If ingestion remains I/O-bound after V4–V6, compare bytes read on synthetic layouts with a full reference and require an independent coverage design before adoption.

## Earlier implementation comparison at `628b4d1`

The first comparison below informed changes now marked complete. This pass checked what happens after verification, on incomplete results and when old readers still hold a snapshot. The most useful new behavior is in directory removal.

### Behaviors to carry into the follow-ups

1. **Verify the directory pair at removal.** `Core/Copy/CopyRun.Move.cs:453–484` opens both directories, compares their identities, refuses unchecked directory streams and removes through the verified handle. FastFiles+ at `crates/ff-ui/src/features/file_operations.rs:2639–2678,2781–2794` stores path pairs and removes by source name. [X5](changes/guard-fallback-replacement-at-publish/design.md) should cover empty directories, destination loss, source replacement and an unreadable stream inventory. Preserve the fallback manifest budget and record skipped cleanup explicitly.
2. **Keep evidence alive through deletion.** `Core/Copy/CopyRun.Move.cs:487–489,874–904` separates a bounded set of held file pairs from re-opened pairs, and keeps stream guards while comparing data and removing the original. In FastFiles+, `verify_named_streams_on_handle` closes each checked stream on loop exit. [X7](changes/guard-fallback-replacement-at-publish/design.md) should probe independent writes after verification, on both sides of the 4 MiB threshold. Count handles and bytes reread. Do not assume identical Windows sharing behavior for every provider.
3. **Separate immutable data from changes.** `Core/FileTree.Changes.cs:397–426` takes snapshots of individual columns. `Core/NativeArray.Snapshot.cs:13–38` shares backing storage when possible and isolates changed pages. [S8–S9](changes/share-storage-trees-through-refresh/design.md) can achieve the important behavior more simply by sharing Rust node and name arrays and tracking coverage and category data separately. Hold an old reader across cancellation and two rule edits. Check that its bytes remain unchanged, count distinct bulk allocations and measure peak private bytes. Avoid native mapping work in the safe core.
4. **Treat invalid refresh evidence as a reason to rebuild.** `Core/Scanning/NtfsMftScanner.Refresh.cs:314–327,395–443` checks the journal position, index shrinkage and amount of change. [J5](changes/preserve-reconciliation-across-restart/design.md) should distinguish a trustworthy cursor from proof of completed recovery. FastFiles+ additionally needs durable recovery intent because partial work can survive a process boundary. Reopen after each checkpoint and compare with a fresh index. A performance threshold can choose a cheaper rebuild, never establish coverage.

### Experiments to defer until the relevant workload is measured

These earlier experiments cover cross-query caches, final name deduplication and optional I/O backends. They remain separate from the new within-query matcher and batch allocation work. Reject a candidate on any output mismatch, broken cancellation or excessive retained memory. Use identical release builds and fixtures for both sides.

| Candidate and local evidence | FastFiles+ experiment | Decision criterion |
| --- | --- | --- |
| **Reuse complete selective matches** — `Core/NameSearch.Index.cs:118–163` and `Core/NameSearch.cs:336–343,397–416` keep a small versioned set of qualifying IDs only when all hits survived selection. | At `ff-engine/src/compact_search.rs:1724–1761`, compare existing trigram filtering with narrowing a complete positive literal result for successive keystrokes. Key by immutable index generation and compatible predicates. Invalidate on scope, visibility, rules or volume changes. | Compare ordered IDs, total, p95 keystroke latency and retained bytes. Include backspace, negatives and a winning hit beyond row 500. Never seed from a capped, timed-out or cancelled response. Skip if existing postings already win. |
| **Reuse expensive expression work selectively** — `Core/NameSearch.Index.cs:13–56,58–115` separates matching from ordering and includes the day in time-sensitive result keys. | Benchmark regex then sort or filter over one immutable generation. Compare no cache with tightly budgeted complete matches. Expire on time boundary and generation change. Avoid retaining an entire index through a cache key. | Verify a midnight rollover, concurrent edit and large broad query. Reject per-node storage if working set grows faster than the repeat-query benefit warrants. |
| **Share repeated names** — `Core/ScanCache.Names.cs:27–71,116–128,190–194` uses deterministic first occurrence and avoids buckets dominated by empty slots. | `ff-indexstore/src/compact_index.rs:1344–1401,1716–1768,2070–2081` appends names and repacks them in final order. Test optional deduplication during final packing only, preserving exact UTF-8 and folded offsets and validating full name equality. | Compare repeated source trees with mostly unique names, multilingual names and case variants. Record build CPU, scratch peak, final arena bytes, reload equality and lookup locality. Reject if peak memory or search tails worsen materially. |
| **Choose read depth by layout** — `Core/Scanning/NtfsMftScanner.QueuedReads.cs:10–29,58–64,82–100` favors sequential reads for dense data, owns each queued buffer and handles split extents separately. | The service already has a sequential reader in `ff-indexsvc/src/volume_scanner.rs:569–602,685–784`. First replay synthetic dense, sparse and split layouts. Compare the current loop with bounded look-ahead only where gap handling dominates. | Count bytes read, records per second, pinned bytes, cancellation drain time and the last contiguous checkpoint under short reads. Preserve the existing service boundary. Never infer device benefit from synthetic throughput alone. |
| **Overlap fallback reads under a fixed budget** — `Core/Copy/CopyRun.Queued.cs:33–51,128–143` limits fallback to before output starts and drains pending reads before releasing buffers. `Core/Copy/CopyRun.Disk.cs:47–81` limits locality planning when probing costs too much. | Compare the existing `ff-ui/src/features/file_operations.rs:1399–1469` loop against a small fixed buffer ring only after X5–X8. Separate same-device, cross-device, small-file and streaming trials. Preserve conflict order, cancellation, stream handling and history. | Record throughput, CPU, memory, post-cancel I/O and first visible progress. Reject if setup hurts ordinary files or if fallback can repeat partially committed work. |

**Priority among these deferred experiments.** Start with selective search reuse if repeat-query traces show a bottleneck, then repeated-name packing if arena bytes dominate. Device-specific queue changes need hardware evidence and carry the highest validation cost. The original SpaceTide constants are implementation choices, not FastFiles+ targets.

## Earlier comparison at the pre-implementation baseline

### Transfer integrity

| Local reference | Observation | FastFiles+ decision and test |
| --- | --- | --- |
| `Core/Copy/CopyRun.Files.cs:111–165,256–299,332–355` | An existing destination gets a staged replacement and a separate publish step. The worker reuses a transfer buffer. | [X1, X3, X4](changes/protect-fallback-destination-commits/design.md) — preserve the target through failed writes. Verify destination identity at cleanup, including an intervening replacement. Profile small-file allocations and large-copy CPU separately. |
| `Core/Copy/CopyRun.Files.cs:381–419,576–624,633–722` | Named data and write completion receive separate handling before a move can remove the original. | [X2](changes/protect-fallback-destination-commits/design.md) — test zero primary bytes with a nonempty secondary stream and a destination without stream support. Preserve all required data or keep the source. Do not adopt another application's exclusions. |

### Storage and UI

| Local reference | Observation | FastFiles+ decision and test |
| --- | --- | --- |
| `Core/Scanning/DirectoryScanner.cs:203–209,487–489,617–627,782–897` and `Core/FileTree.Links.cs:9–68` | Tracks incomplete directories and distinguishes the counted hard-link name from aliases. Refresh can reassign the charge. | [A4–A6](changes/report-storage-coverage-and-hard-links/design.md) — use an exact-versus-estimated indicator, preserve all paths, count proven shared allocation once. Compare both scan orders and remove the charged name. |
| `Cli/LargestFiles.cs:46–85` | Selects the metric and filters the traversal before admitting a file to a bounded heap. | [S4–S7](changes/rank-storage-results-per-filter/design.md) — reuse existing heaps with the right eligible population. Test rare categories hidden below the global cutoff and sparse-file reversals. |
| `UI/Controls/TreemapChart.Light.cs:19–64,246–274` and `TreemapChart.Paint.cs:183–219` in the same folder | Cancels obsolete tint work and releases spare rendering state when idle. | [U6–U7](changes/keep-storage-rendering-cancellable/design.md) — keep hit geometry paired with pixels, budget spare resources together and measure repeated resize under pressure. A second full-size buffer can increase peak memory. |
| `Core/StuckCalls.cs:12–18,232–309` | Separates a requested stop from completion of a blocked native call. | [U5](changes/keep-storage-rendering-cancellable/design.md) and [H4–H7](changes/tie-preview-results-to-window-lifetime/design.md) — detach the visible generation promptly, bound retiring jobs and test a provider that ignores cancellation. Avoid thread termination and keep handle ownership until the call returns. |

### Indexing and search

| Local reference | Observation | FastFiles+ decision and test |
| --- | --- | --- |
| `Core/NameSearch.Rows.cs:130–172` | Partitions matching into blocks with worker-local evaluation and cancellation. It still reserves output proportional to the input population. | [M1–M3](changes/stream-cold-search-candidates/design.md) — reuse the cancellation idea. FastFiles+ has capped results, so retain only bounded input batches and ranking state. Delay a nonzero partition after the caller finishes. |
| `Core/FileTree.cs:435–470,508–559` | Separates construction scratch from long-lived packed storage and supports file-backed allocation. | [B3–B4](changes/bound-reconciliation-memory/design.md) — measure transient duplication separately from retained index memory. Compare paged or spillable scratch with resident tracking, including WAL traffic and full-sweep stalls. Preserve the existing SQLite owner. |

### Incremental storage refresh

`Core/Scanning/DirectoryScanner.Refresh.cs:46–64` rejects incremental refresh when its evidence is stale, incomplete or no longer compatible. This is a useful model for a future storage refresh experiment. First prove stable identity, allocation coverage and scope validity in A4–A6. Only consider incremental refresh if repeat scans are a measured bottleneck. Compare against a fresh scan after journal gaps, moves, link changes, rule changes and unavailable volumes. Keep the existing unprivileged full-scan path. This experiment is outside the required implementation checklist.

The two projects have different runtime, privilege and persistence choices. Test against a FastFiles+ baseline on identical fixtures before attributing a benefit to any design.
