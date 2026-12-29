## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- X1 · High. `crates/ff-ui/src/features/file_operations.rs:3741–3773,3948–3959` selects the long-path fallback. At 949–984 replacement clears read-only and opens the approved destination with CREATE_ALWAYS before reading source bytes. At 1086–1091 only non-replacements get abort cleanup. Cancel, short write or disk-full can destroy the previous contents and leave a partial file.

- X2 · High. `crates/ff-ui/src/features/file_operations.rs:895–935,990–1115,1539–1553` streams one ordinary data handle plus selected attributes. There is no named-stream transfer or capability check before cross-device source removal. A nonempty alternate stream can be lost even if the primary stream is empty.

- X3 · High, race. At `crates/ff-ui/src/features/file_operations.rs:1102–1125,1384–1398,1481–1501` the destination handle closes before path-based attribute updates. The cleanup manifest carries source identity alone. Replace or remove the first destination while a later sibling copies. Source verification can still authorize unlinking the only remaining copy of the first payload.

- X4 · Performance. `crates/ff-ui/src/features/file_operations.rs:514–515,990–1025,1162–1171,1465–1479` allocates a fresh 64 KiB buffer and computes a bytewise checksum for every fallback file, including plain copies without a manifest and files above the 4 MiB recheck threshold. Profile CPU, allocations and rereads separately.

## Goals / Non-Goals

Preserve the existing F source checks, shell behavior and same-volume rename. Limit publication guarantees to each file. Avoid promising an atomic directory merge.

## Decisions

1. Reserve an operation-owned sibling, stream and verify before publishing, then revalidate the approved destination or absence at commit. Keep prior contents and attributes intact on failure. Resolve unsupported replacement semantics conservatively.

2. Inventory named data and preserve it when supported. Retain the source on unknown capabilities, incomplete verification or an unrepresentable stream. Protect the published destination identity and content through each source removal. A final path-existence check leaves a race.

3. Reuse bounded per-worker buffers and calculate only verification data with an actual consumer. Compare large and tiny files without relaxing source or destination checks. See [SpaceTide comparison](../../SPACETIDE-REVIEW.md) for transfer references.

## Risks / Trade-offs

Staging costs space and handles → fail safely under quota or sharing conflicts and recover only artifacts whose ownership can be proved.
