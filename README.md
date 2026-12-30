# FastFiles+

**FastFiles+** is a Windows 10/11 native daily-driver file manager built around a strict **three-process privilege split**, hardware-accelerated **Direct3D 11 / Direct2D 1.1 / DirectWrite / DirectComposition + Mica Alt** rendering, and a lock-free multi-core **UFFS-inspired `CompactSearchIndex`** with streaming `.ffidx` v5 binary cache persistence.

## Architecture & Security Invariants

- **Three-Process Privilege Split:**
  - `FastFilesIndexSvc` (`LocalSystem` raw MFT/USN relay, `#![forbid(unsafe_code)]` untrusted NTFS parser in `ff-ntfs-parser` with zero-alloc `UsnRecordView<'a>`).
  - `FastFilesEngine` (unprivileged per-session index/search/crawler/snapshot owner with SQLite WAL+FTS5, pre-`quick_check` pager PRAGMAs, `CompactSearchIndex`, low-RSS direct `build_from_store` cold rebuild, regex literal prefiltering, and `fuzzy:` search).
  - `FastFiles` (unprivileged native Win32/Direct2D/DirectComposition UI shell with `#![forbid(unsafe_code)]` `ff-ui-core`, live Windows UI Automation bridge `uia_bridge`, SSE2 4-wide striped `CushionTreemap` rasterizer, tuned `ParallelStorageScanner`, pure-Rust in-process zip/tar/gzip with zip-bomb & Zip-Slip guards, and dark-mode dialog polish).
- **Strict UI/Store Isolation:** `ff-ui-core`, `ff-ui-win32`, and `ff-ui` NEVER depend on `ff-indexstore`; the UI reads immutable generation-named memory-mapped directory snapshots in-process (zero IPC per keystroke).
- **Closed Protocol & Fail-Closed Production Auth:** Fixed command enums (`MessageType` 1..23 excl. 11; `UiMessageType` 1..25), 1 MiB `kMaxFrameSize` validated before allocation, `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)`, symmetric peer image-path + pinned Authenticode verification, and fail-closed production `release` builds without configured thumbprints.

## Requirements

- 64-bit Windows 10 or 11 and a graphics driver with Direct3D 11.
- To build: Rust 1.98 or newer (MSVC toolchain, with the Visual Studio C++ build tools and a Windows SDK) and PowerShell 7.
- Free disk space: a full development build takes several gigabytes in `target\`. The search index of a drive with a million files takes one to two gigabytes in `%LOCALAPPDATA%\FastFiles`.

## Building

For your own computer, without administrator rights or certificates:

```powershell
.\dev.ps1 deploy-desktop                          # Builds and stages Desktop\FastFilesPlus\
.\dev.ps1 deploy-desktop -Destination C:\Apps\FF   # The same in another folder
```

The folder holds `FastFiles.exe`, `FastFilesEngine.exe`, the optional service, and a `QUICKSTART.md`. Start `FastFiles.exe`, and keep it next to `FastFilesEngine.exe`. Close FastFiles+ before you stage a new build over a running one. These `release-test` builds are unsigned and skip the check of their own components, so do not give them to other people.

A production `release` build only compiles when it knows the certificate its parts are signed with: set `FASTFILES_ENGINE_SIGNATURE_THUMBPRINT` and `FASTFILES_INDEX_SVC_SIGNATURE_THUMBPRINT` to the 40-digit thumbprints, build, then sign the programs with those certificates. `install-local-service` does this with a certificate it makes for your computer.

## Operating Modes

1. **Without the service (default, no elevation).** The engine crawls the drives as your user. The first crawl of a large drive takes minutes of heavy processor use. Later changes are picked up by watching the folders you open and by a repeated crawl, so search results elsewhere can be up to about half an hour old.
2. **With the indexing service (optional).** A `LocalSystem` service reads the NTFS file table and change journal, so whole drives are indexed quickly and stay current.

   ```powershell
   .\dev.ps1 install-local-service -Elevate
   # The first time: sign out of Windows and in again
   .\dev.ps1 verify-live-service
   .\dev.ps1 uninstall-local-service -Elevate   # Remove the service later if desired
   ```

   The service answers only members of the group `FastFilesUsers`. Installing adds you to it, but Windows notices that only when you sign in, so sign out and in again once. Until then FastFiles+ works as without the service.

   Installing creates a self-signed certificate named `CN=FastFiles Local Workstation`, trusts it for the whole computer, creates the group `FastFilesUsers`, and installs to `%ProgramFiles%\FastFiles`. Uninstalling removes the service and that folder. It leaves the certificate, the group and `%LOCALAPPDATA%\Programs\FastFiles`; remove those by hand if you no longer want them.

## Using FastFiles+

`Ctrl+Shift+P` opens the command palette, which lists every command with its shortcut. Shortcuts can be changed under Settings (`Ctrl+,`). Useful ones: `Ctrl+F` search, `Ctrl+L` address bar, `Ctrl+Shift+F` filter this folder, `Space` quick look, `Ctrl+\` dual pane, `Alt+P` details pane, `Ctrl+Shift+R` batch rename, `Ctrl+Shift+S` analyze storage, `Ctrl+Z` undo.

`FastFiles.exe <folder>` starts in that folder.

Search takes words and these filters. Put `-` before a term to exclude it.

| Filter | Finds |
| --- | --- |
| `ext:pdf` | Files with an extension |
| `kind:image` | `document`, `image`, `video`, `audio`, `archive`, `code`, `executable`, `folder` or `file` |
| `name:` `path:` | Text in the name or the path |
| `size:` `ondisk:` | Size, for example `size:>100mb` |
| `dm:` `created:` | Date modified or created |
| `dir:photos` | Folders with that text in the name |
| `is:` | `folder`, `file`, `empty` or `hidden` |
| `regex:` `fuzzy:` | A regular expression, or letters in order with others between them (`fuzzy:rpt` finds `report`) |

`|` means "or", as in `ext:pdf | ext:docx`. Inside `regex:` it belongs to the expression.

Folders and drives that you leave out under Settings > Indexing do not appear in searches. You can still open them. Storage analysis leaves such folders out of its totals.

## Your Data

Everything is in `%LOCALAPPDATA%\FastFiles`. Nothing is sent over the network.

| File | Contents | If deleted |
| --- | --- | --- |
| `settings.json`, `shortcuts.json` | Your settings and shortcuts | Defaults return |
| `workspace.json` | Pinned and recent folders, tabs, window position | FastFiles+ starts fresh |
| `fastfiles.db`, `*.ffidx` | The search index, which includes the names of your files | Rebuilt by a new crawl |
| `logs\` | Diagnostics, opened with "Open Logs Folder" in the palette | Created again |

Close FastFiles+ before you change or delete these files, and give the engine a few seconds to end.

## Troubleshooting

- **It does not start:** read the message, then `%LOCALAPPDATA%\FastFiles\logs\diagnostics.log`.
- **Search finds nothing or too little:** the first crawl may still be running. The status bar and Settings > Indexing show the state of each drive.
- **A file operation failed:** "Last Operation Errors" in the palette lists what went wrong.
- **The index seems wrong:** close FastFiles+, wait for `FastFilesEngine.exe` to end, and delete `fastfiles.db*` and `*.ffidx`.

## Known Limits

- Gallery shows at most 20,000 pictures and looks six folders deep.
- Screen readers see Disk Map and Storage Analysis only as a single pane.
- There is no automatic update.

## Developer Commands

```powershell
.\dev.ps1 check                        # UI/store isolation, forbid(unsafe_code), rustfmt, clippy -D warnings
.\dev.ps1 test                         # Full workspace test suite (including IPC, UIA, SIMD diff, golden wire tests)
.\dev.ps1 bench                        # Release-test performance benchmarks
.\dev.ps1 build -Profile release-test  # Optimized unsigned build in target\release-test
.\dev.ps1 deploy-desktop               # The same, staged as a folder on the Desktop
```
