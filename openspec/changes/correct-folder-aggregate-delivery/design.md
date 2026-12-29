## Context

Static review of `abd9afc`. Runtime impact remains to be measured.

- G1 · High. `crates/ff-ui/src/shell/engine_client.rs:173–174,1166–1195` passes item count, logical bytes, allocated bytes, known count and total count. `crates/ff-ui/src/shell/window_shell.rs:2205–2241,5670–5688` relabels the first three and adds the last two. A V2 reply of (7, 9000, 12288, 7, 7) becomes 7 logical bytes, 9000 allocated bytes and 14 items before display. `crates/ff-ui/src/shell/inspector_pane.rs:279–302,675–715,997` also conflates unknown and zero with fallback values.

- G2 · High. `crates/ff-ui/src/shell/window_shell.rs:2159–2208,3234–3312` requests the current folder on a cache hit. `crates/ff-ui/src/shell/file_list_view.rs:450–459` looks for its path among child rows. Selecting a child resets inspector totals (`crates/ff-ui/src/shell/inspector_pane.rs:254–273,985`) without a matching request. Cold arrivals and ignored incomplete replies can strand the calculating state.

- G3 · Performance. `crates/ff-engine/src/ui_server.rs:808–830,924–932,1341–1372` handles aggregates on the pipe reader. `crates/ff-engine/src/index_pipeline.rs:2854–2900` can hold shared state across the hot traversal. `crates/ff-indexstore/src/projection.rs:775–825` tracks descendants and `crates/ff-indexstore/src/store.rs:1755–1856` can query once per directory. A large tree can delay the next cancel on that connection.

## Goals / Non-Goals

Keep the existing aggregate semantics and wire layouts. Avoid starting recursive work for every list row.

## Decisions

1. Adapt each protocol version into a named result at decode time. Keep coverage counts and status separate from totals. Another positional closure would allow the same type-correct swap.

2. Resolve the selected target on selection and on late identity arrival. Check pane, request, path and identity before delivery, including same-path replacements. End pending state on every terminal outcome.

3. Coalesce repeated identities in a bounded worker. Prefer a consistent read session or immutable view over the live writer lock. Measure batched traversal against the cold fallback and keep cycle protection.

## Risks / Trade-offs

Long reads can pin WAL pages → bound outstanding work, cancel obsolete reads and check reader lifetime under churn.
