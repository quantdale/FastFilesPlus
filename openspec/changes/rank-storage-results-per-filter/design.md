## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- S4 · High. `crates/ff-ui-core/src/storage/tree.rs:1023–1032,1096–1128,1175–1177` retains 500 largest files and 200 recent files globally. `crates/ff-ui/src/features/storage_analysis_view.rs:514–526,547–559` then applies category filters. With 500 larger videos and one document the document list can appear empty.

- S5 · High. `crates/ff-ui/src/shell/window_shell.rs:2171–2189` uses default logical ordering (`crates/ff-ui/src/features/parallel_storage_scanner.rs:77–82`). `crates/ff-ui/src/features/storage_analysis_view.rs:512–570,586–642,1779–1788` reuses the same file and folder winners on metric toggle. A sparse file can outrank a larger physical allocation. Category folder rows populate both metrics from one value.

- S6 · Medium. `crates/ff-ui/src/features/settings_dialog.rs:1620–1640,2035,2832–2844` edits storage categories. `crates/ff-ui/src/features/parallel_storage_scanner.rs:829–834` and `crates/ff-ui-core/src/storage/tree.rs:737–829` use built-in extension mapping. Saved category edits have no corresponding input to this scan path.

- S7 · Performance. `crates/ff-ui/src/features/storage_analysis_view.rs:419–423,528–570,1933–2010` computes category folder totals during render. It allocates one u64 per node, walks child ranges twice, caches one key and copies all extension summaries before truncation. At one million nodes the sums alone occupy 8 MB.

## Goals / Non-Goals

Preserve current UI row limits, recent cutoff, tie breaking and original file identities. E owns settings persistence. A4–A6 define the inputs for truthful allocated rankings.

## Decisions

1. Compute bounded winners over eligible rows for each category and metric. Compare precomputed heaps with lazy asynchronous ranking. Sorting existing winners misses candidates outside the original cap.

2. Version classification by committed category configuration. Define duplicate extension precedence, unknown extensions and supported category count. Invalidate derived rankings without re-enumerating the filesystem when source data suffices.

3. Compute folder summaries outside paint with directory-sized scratch, retain distinct metric fields and bound cached variants. Apply only the current tree, settings and filter revision.

## Risks / Trade-offs

Per-filter caches can multiply memory → measure retained bytes, cold and repeat switches, and compare every ordered row to a full reference evaluation.
