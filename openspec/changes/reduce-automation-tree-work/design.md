## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- T1 · High for assistive users. `crates/ff-ui/src/shell/window_shell.rs:3916–3962` builds focus from a location while `crates/ff-ui/src/shell/file_list_view.rs:1822–1829,1861–1909` uses `search:results` for result rows. A focused search item can have no matching provider.

- T2 · Performance. `crates/ff-ui/src/shell/window_shell.rs:1680,2144,4868,5639,5664` has a client-demand check for resize but other refreshes can construct every row descriptor. `crates/ff-ui/src/shell/file_list_view.rs:1861–1909` includes offscreen rows and `crates/ff-ui-win32/src/uia_bridge.rs:447–465` rebuilds the tree.

- T3 · Performance. `crates/ff-ui-win32/src/uia_bridge.rs:730–734,956–990` resolves owned descriptors and finds sibling positions through the parent children. Repeated next-sibling steps over a wide list can copy and scan a list of length N at each step.

## Goals / Non-Goals

Keep offscreen rows reachable and preserve UI Automation events, stable identity and supported actions. Avoid introducing an accessibility-only second source of truth.

## Decisions

1. Use one scope and identity builder for focus and rows. Explicitly clear a removed focus target and verify the provider returned to a real client.

2. Defer unused construction until demand, then coalesce updates by model revision. Reuse unchanged structure for focus and selection. Dropping offscreen children would break traversal.

3. Index child positions or direct neighbors on publication and share immutable descriptor data. Validate generation on action dispatch so detached providers fail safely.

## Risks / Trade-offs

Lazy initialization can miss first focus → test first attachment after navigation, active-client events, removal and bidirectional traversal.
