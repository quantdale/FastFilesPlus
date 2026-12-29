## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- H4 · High. `crates/ff-ui/src/features/quick_look_window.rs:269–277,288–304,1133,1180–1181,1210–1223` creates a controller only when absent. Direct destruction via Escape, Space or WM_CLOSE bypasses close(), leaving a controller bound to an old HWND and holding sibling paths and preview buffers. Reopening can target a dead window.

- H5 · High, race. `crates/ff-ui/src/features/quick_look_window.rs:391–455,1047–1059` clears display state but updates current_request_id only on dispatch. Switch from slow A to a placeholder, folder or oversized B. A late result can overwrite B. `crates/ff-ui/src/shell/window_shell.rs:3354–3380` also clones every sibling path and selects index zero if the requested target is missing.

- H6 · Conditional leak. `crates/ff-ui/src/features/settings_dialog.rs:507–522,1555–1583,2598–2601` transfers a boxed vector through a window message with no matching drain on destruction. A successful post just before destroy can escape reclamation. `crates/ff-ui/src/features/preview_controller.rs:984–1009,1172–1187` can post after a last-current check and a concurrent drain in `crates/ff-ui/src/features/quick_look_window.rs:1214–1223` or `crates/ff-ui/src/shell/window_shell.rs:4546–4588`.

- H7 · Performance. `crates/ff-ui/src/features/preview_controller.rs:1159–1171` delays completion by up to 16 sleep iterations after provider work. This cannot prevent obsolete decoding. `crates/ff-ui/src/features/quick_look_window.rs:408–440` also performs path-dependent checks directly during UI navigation.

## Goals / Non-Goals

Cover window lifetimes, posted payloads and preview dispatch. H1–H3 cover native icon and thumbnail caches. Preserve preview size limits and cloud policy.

## Decisions

1. Retire the window generation on every destruction route. Bind the next controller to the new recipient. Revoke old request identity before any early return and require a matching window, target and request at delivery.

2. Use receiver-owned bounded result slots and wake-only messages or prove equivalent synchronized closure. Close admission before draining. Drop stale arrays, decoded pixels and sibling buffers even when no new preview opens.

3. Coalesce rapid edits before costly provider work and evaluate slow metadata off the foreground path. Share a stable sibling view or materialize lazily. Never substitute an unrelated first file for an explicit missing target.

## Risks / Trade-offs

Joining blocked preview calls during destruction can freeze the window → separate receiver retirement from bounded background cleanup and exercise repeated reopen.
