## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- A4 · High. `crates/ff-ui/src/features/parallel_storage_scanner.rs:990–999,1045–1049` marks initial failures but treats every FindNextFileW error like a clean end. A failed second page can yield an apparently complete tree. `crates/ff-ui/src/shell/window_shell.rs:6040–6085` distinguishes worker failure but can cache a partial tree as the last displayed result.

- A5 · High. `crates/ff-ui/src/features/parallel_storage_scanner.rs:1028–1041` supplies logical fallback bytes with allocation unknown. `crates/ff-ui-core/src/storage/tree.rs:901–941,1038–1045,1076–1092` adds fallback values and sets known on any known child or no children. A known empty folder plus an unknown file can make a mixed estimate look exact.

- A6 · Conditional overcount. `crates/ff-ui/src/features/parallel_storage_scanner.rs:305–323,1116–1123,1187–1206,1239–1246` records one size per name without a file ID. `crates/ff-ui-core/src/storage/tree.rs:913–928` adds all of them. Two names of the same NTFS file can double the apparent allocated space. The logical per-path view remains useful.

## Goals / Non-Goals

Limit changes to storage accounting. Do not collapse paths in normal browsing or promise that deleting an alias frees its reported allocation. Keep unsupported devices usable.

## Decisions

1. Classify enumeration termination and propagate partial coverage from nested nodes to both views. Preserve the distinction between a finished worker and a complete listing. Mark cancelled or failed cached results visibly incomplete.

2. Represent completeness separately from byte sums. Preserve known zero, unknown and partial through folder, category, extension and map summaries. Do not present estimates as measured allocation.

3. Use stable volume-scoped file identities where available. Preserve every alias for navigation and attribute measured physical bytes deterministically once within scope. Label non-deduplicated estimates when identity is unavailable. Compare enumeration formats before introducing extra per-file opens.

## Risks / Trade-offs

Identity collection can increase I/O and memory → benchmark NTFS, unsupported providers and cloud placeholders. Never infer identity from equal names, sizes or timestamps.
