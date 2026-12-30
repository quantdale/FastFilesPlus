# AGENTS.md

This file provides guidance to coding agents working in this repository.

FastFiles+ is a native Windows 10/11 file manager: a Rust 2024 workspace (Rust 1.98+, MSVC toolchain, PowerShell 7) of 13 crates under `crates/`. `README.md` covers user-facing behavior, operating modes, search syntax and data files.

## Commands

`dev.ps1` is the entry point; run it from PowerShell.

```powershell
.\dev.ps1 check        # Isolation, forbid(unsafe) and source-rule gates, rustfmt, clippy -D warnings, git diff --check
.\dev.ps1 fmt -Fix     # Apply rustfmt
.\dev.ps1 test         # cargo test --workspace --features ff-ipc/ipc-testing, programs side by side
.\dev.ps1 bench        # Ignored perf_* suites, release-test profile
.\dev.ps1 build        # Debug build; -Profile release-test for an optimized unsigned build
```

One crate, one test file, one test:

```powershell
cargo test -p ff-search
cargo test -p ff-engine --test engine_smoke
cargo test -p ff-engine --test engine_smoke small_snapshot_export_does_not_load_a_large_volume
```

- Benchmarks and measurements are `#[ignore]`d. Run them with `--profile release-test --features ff-setup/release-test ... -- --ignored --nocapture --test-threads=1` (exact lines in the `bench` case of `dev.ps1`).
- A plain `cargo build --release` fails on purpose: `ff-setup/build.rs` requires `FASTFILES_ENGINE_SIGNATURE_THUMBPRINT` and `FASTFILES_INDEX_SVC_SIGNATURE_THUMBPRINT`. Use the `release-test` profile together with the `ff-setup/release-test` feature for unsigned optimized builds.
- `install-local-service`, `uninstall-local-service` and `deploy-desktop` change the machine (certificates, a LocalSystem service, `%ProgramFiles%`, the Desktop). They are not part of a normal edit/test loop.

### Running the app

Build the workspace, then start `target\debug\FastFiles.exe`; it launches the `FastFilesEngine.exe` next to it. Both use the real profile in `%LOCALAPPDATA%\FastFiles`. For an isolated engine pass `--data-dir`, `--ui-pipe`, `--snapshot-prefix` and `--ui-owned <pid>`, as `ff-engine/tests/c3_engine_concurrency_probes.rs` does.

## Architecture

### Three processes

| Process | Crate | Privilege | Role |
| --- | --- | --- | --- |
| `FastFilesIndexSvc` | `ff-indexsvc` | LocalSystem, optional | Stateless relay of raw MFT/USN records. Parses with `ff-ntfs-parser`. |
| `FastFilesEngine` | `ff-engine` | User, one per session | Owns the SQLite index, search, crawling, directory watching and snapshots. |
| `FastFiles` | `ff-ui` | User | Win32/Direct2D shell. |

`FastFilesSetup` (`ff-installer`) and the read-only diagnostic CLI `fftest` (`ff-probe`) are separate binaries. `ff-setup` holds what they and the processes share: pipe/service identifiers, ACLs, Authenticode pinning.

The app must stay fully usable without the service. In that mode `background_crawler` and `directory_watcher` feed the index; with it, `volume_session_manager` runs MFT scans and journal replay through `privileged_connection`.

### How data reaches the UI

1. Engine → service: named pipe `\\.\pipe\FastFiles.Svc.Ctrl`, messages in `ff-protocol/src/commands.rs`.
2. UI → engine: named pipe `\\.\pipe\FastFiles.Ui.Ctrl.<SessionId>`, messages in `ff-protocol/src/ui_protocol.rs`. The two ends are `ff-engine/src/ui_server.rs` and `ff-ui/src/shell/engine_client.rs`.
3. Directory listings do not travel over the pipe. `snapshot_publisher` writes immutable, generation-named shared-memory sections and announces the new generation; the UI maps and decodes them in-process.
4. When the engine is missing or its data is not known to be current, the UI reads the disk itself: `folder_worker` for listings, `search_worker` for search. Changes to search semantics or ordering usually need to hold in both the engine and this fallback.

`ff-ipc` does the pipe framing and overlapped I/O for both pipes.

### Index and search (engine)

`index_pipeline.rs` is the authority. It owns the SQLite store (`ff-indexstore/src/store.rs`, WAL + FTS5) and the bounded in-memory `Projection`, and commits to SQLite before updating the projection.

`search_indexed` tries `CompactSearchIndex` first (immutable, lock-free, cached on disk as `fastfiles.ffidx`). It is used only while proven fresh. After a commit, `compact_overlay.rs` hides the changed entries' indexed versions and adds their current ones, if the write described its changes through `note_compact_entry_changes_locked`; otherwise queries take the live projection/SQLite path until the rebuild finishes. All paths must return the same ordered IDs and truncation (`tests/compact_overlay_parity.rs`). A new write path must therefore advance the mutation and generation counters, or searches will go stale.

Indexing rules act twice. Rows that a user's rule leaves out are not stored, so the index cannot answer for a folder with such a rule below it: `IndexPipeline::index_may_omit_entries` makes the listing come from the disk, and its folder size is reported as incomplete. The default rules for system folders keep the rows, and `compact_exclusions.rs` hides them from searches only.

Query parsing, matching and ranking are in `ff-search`, which the engine and the UI fallback share.

### UI layering

- `ff-ui-core`: headless models, layout math, command registry, theme. No Win32, no unsafe. Put testable logic here; `seams/` holds small pure decision/layout modules.
- `ff-ui-win32`: reusable Direct2D, DirectComposition, UI Automation and dialog infrastructure.
- `ff-ui`: `shell/` (window, panes, engine client, workers) and `features/` (file operations, storage scan, previews, dialogs). The two talk through the traits in `shell_bridge.rs`. `window_shell.rs` is the coordinator.

Background work posts results back with the messages declared in `app_messages.rs`. Workers go through the bounded lanes in `worker_lane.rs`, and results carry a generation or request ID so that late ones are dropped.

## Invariants

- `ff-ui-core`, `ff-ui-win32` and `ff-ui` must never depend on `ff-indexstore`, even transitively. `dev.ps1 check` enforces it.
- `ff-ntfs-parser` and `ff-ui-core` keep `#![forbid(unsafe_code)]`. Elsewhere each unsafe block needs a `// SAFETY:` comment, since clippy warnings fail the check.
- Wire and shared-memory layouts are frozen by `ff-protocol/tests/wire_golden_compat.rs`. Add new message types or versioned payloads rather than changing existing ones. Message enums are closed, and frames are limited to 1 MiB, checked before allocation.
- Process trust fails closed: peers are checked by image path and pinned signature. Debug and `release-test` builds relax this; production `release` must not.
- A process reaches the live profile (settings, session, logs, session engine) only after `user_profile::enable` in `main`, so tests never touch it. Keep tests on temp directories and unique pipe/section names. A test that spawns a FastFiles program must also point its `LOCALAPPDATA` at a temp directory.

## Conventions

- The code was ported from C++. Comments naming `*.h`/`*.cpp` files or `src/ui/...` paths refer to that older source, which is not in this repository.
- Short IDs in comments, test names and commits (`X5`, `H8-H11`, `Q1`) are review findings. Each is explained in a design under `openspec/changes/`; `openspec/APPLY-PROMPT.md` maps IDs to changes and lists required regression checks. `openspec/` may be untracked and so absent from other worktrees.
- `VERSION` is the product version embedded in the binaries; the `version` in `Cargo.toml` is not.
