## 1. Reproduce and baseline

- [x] 1.1 Reopen Quick Look after each destruction route while A is decoding. Navigate to an oversized B, a placeholder and an explicit missing path. Force the old callback to finish last.
- [x] 1.2 Pause delivery after successful post and before receiver destruction for settings and preview. Count payload drops, retained pixels, sibling allocations and provider invocations.

## 2. Implement

- [x] 2.1 Unify close paths, revoke target identity before early exits and bind controller lifetime to the live recipient. Prevent fallback to the wrong sibling.
- [x] 2.2 Replace orphanable message ownership with bounded receiver-owned delivery or equivalent synchronized reclamation. Release abandoned preview state on every close.
- [x] 2.3 Coalesce before decoding, move slow metadata checks off the UI path and bound sibling materialization during repeated navigation.

## 3. Verify

- [x] 3.1 Run file_ops_and_preview_integration and window_shell_handle_stability with rapid reopen and fake slow providers. Verify no stale image, no cloud recall, balanced payloads and bounded time to the final item.
