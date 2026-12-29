## Context

Static review of `217244d...628b4d1`. Rust paths start at `crates/` and adjacent references use the same module. These are code paths and test hypotheses. No runtime deltas have been measured.

- X5 · High. `ff-ui/src/features/file_operations.rs:701–735,2639–2678,2781–2794,2437–2446` stores directory path pairs and calls `RemoveDirectoryW` on the source path without checking either identity. An empty replacement at the old source name may be removed, or an empty original may vanish after its destination disappeared. The file-only stream checks also miss named data on an otherwise empty directory. See SpaceTide’s `CopyRun.Move.cs:453–484`.

- X6 · High, Windows race to reproduce. In the same file at `1969,2002–2018,2061–2088`, the test hook precedes reopening the destination. The final guard allows delete sharing and the replace call targets a path. The code never conditions that call on the identity of the occupant at commit. Test a rename and a newly created occupant after validation, including parent rebinding. Determine which operations succeed on each supported backend before claiming observed loss.

- X7 · High, provider-dependent. At `544,1471–1538,1859,2253–2321`, verification opens individual streams only for values up to 4 MiB and releases each before unlink. Larger streams get inventory checks. The base handle is relied on to exclude changes to independently opened streams. Probe same-length changes to each side during the gap and require demonstrable protection through removal.

- X8 · Medium. At `2115–2137,2303–2319`, the published metadata write result is ignored. Cleanup can clear read-only and then fail to delete without restoring it. A reported success can omit timestamps or attributes, and an aborted move can leave changed source attributes.

## Goals / Non-Goals

Keep staged replacement and low allocation overhead. Limit scope to fallback operations, including nested and empty directories. Preserve successful history entries only for completed items.

## Decisions

1. Capture stable source and target directory identities, validate both under protection through post-order removal, and retain the source on uncertain stream coverage. Account for identity storage in the manifest cap. A second path lookup alone still permits a swap.

2. Use an OS-supported conditional publication protocol where proven. Otherwise return a conflict or unsupported outcome with the original intact. Avoid a delete-then-rename gap. Protect stream evidence until the irreversible step or decline source deletion. Use bounded handle budgets, including alternate streams.

3. Stage required metadata where feasible. Define warning versus failure for optional fields and report already-published copies distinctly. Restore any cleared flags on failed unlink through the same verified handle.

## Risks / Trade-offs

More open handles can raise contention. Run tests in disposable NTFS fixtures with fault injection for unsupported providers. Never exercise these races on user files.
