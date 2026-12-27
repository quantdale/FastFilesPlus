# FastFiles+

**FastFiles+** is a Windows 10/11 native daily-driver file manager built around a strict **three-process privilege split**, hardware-accelerated **Direct3D 11 / Direct2D 1.1 / DirectWrite / DirectComposition + Mica Alt** rendering, and a lock-free multi-core **UFFS-inspired `CompactSearchIndex`** with streaming `.ffidx` v3 binary cache persistence.

## Architecture & Security Invariants

- **Three-Process Privilege Split:**
  - `FastFilesIndexSvc` (`LocalSystem` raw MFT/USN relay, `#![forbid(unsafe_code)]` untrusted NTFS parser in `ff-ntfs-parser` with zero-alloc `UsnRecordView<'a>`).
  - `FastFilesEngine` (unprivileged per-session index/search/crawler/snapshot owner with SQLite WAL+FTS5, pre-`quick_check` pager PRAGMAs, `CompactSearchIndex`, low-RSS direct `build_from_store` cold rebuild, regex literal prefiltering, and `fuzzy:` search).
  - `FastFiles` (unprivileged native Win32/Direct2D/DirectComposition UI shell with `#![forbid(unsafe_code)]` `ff-ui-core`, live Windows UI Automation bridge `uia_bridge`, SSE2 4-wide striped `CushionTreemap` rasterizer, tuned `ParallelStorageScanner`, pure-Rust in-process zip/tar/gzip with zip-bomb & Zip-Slip guards, and dark-mode dialog polish).
- **Strict UI/Store Isolation:** `ff-ui-core`, `ff-ui-win32`, and `ff-ui` NEVER depend on `ff-indexstore`; the UI reads immutable generation-named memory-mapped directory snapshots in-process (zero IPC per keystroke).
- **Closed Protocol & Fail-Closed Production Auth:** Fixed command enums (`MessageType` 1..23 excl. 11; `UiMessageType` 1..25), 1 MiB `kMaxFrameSize` validated before allocation, `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)`, symmetric peer image-path + pinned Authenticode verification, and fail-closed production `release` builds without configured thumbprints.

## Operating Modes

1. **Degraded / Folder-Watch Mode (Default — Zero Elevation):**
   - Works out of the box with no administrator rights or certificates.
   - Launch `FastFiles.exe` alongside `FastFilesEngine.exe`.
2. **Option A Local Privileged MFT/USN Service (Optional Instant Full-Drive NTFS Indexing):**
   ```powershell
   .\dev.ps1 install-local-service -Elevate
   .\dev.ps1 verify-live-service
   .\dev.ps1 uninstall-local-service -Elevate   # Remove service later if desired
   ```

## Developer Commands

```powershell
.\dev.ps1 check                        # UI/store isolation, forbid(unsafe_code), rustfmt, clippy -D warnings
.\dev.ps1 test                         # Full workspace test suite (including IPC, UIA, SIMD diff, golden wire tests)
.\dev.ps1 bench                        # Release-test performance benchmarks
.\dev.ps1 build -Profile release-test  # Optimized unsigned daily-driver build
.\dev.ps1 deploy-desktop               # Stage signed/release FastFilesPlus.exe directly on Desktop
```
