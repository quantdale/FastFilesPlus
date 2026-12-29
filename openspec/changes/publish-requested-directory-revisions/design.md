## Context

Static review of `217244d...628b4d1`. Rust paths start at `crates/` and adjacent references use the same module. These are code paths and test hypotheses. No runtime deltas have been measured.

- P5 · High. `ff-engine/src/ui_server.rs:1029–1042,1589–1603,2005–2033` treats a cache hit as recency-only, but recency decides which entries fit. A and B each fit alone. After publishing B without A, an unchanged A request can hit the no-op signature forever.

- P6 · High. At `1883–1996,2041–2072,2101–2108,2134–2158`, oversize handling adopts the current working-set revision after capturing candidates. An intervening insertion B can be credited to a generation missing B. Errors can also be announced for stale owners before the revision check.

- P7 · High, scheduling race. At `1593–1598,1608–1615,1622–1647` the final pending check and clearing in-flight occur in separate critical sections. After the loop guard unlocks, another caller can set pending and wait. The drop guard clears in-flight and wakes it without a publisher left to service that request.

- P8 · Medium. At `2115–2129,2145–2158` a failed publication, including a failed demand-only retry, reports only the first selected path. Other outstanding requests lack a guaranteed terminal outcome from this pass.

## Goals / Non-Goals

Keep the exact mapping byte limit and coalescing while satisfying each current demand. Leave watch ownership and existing peer formats intact.

## Decisions

1. Track which paths and owner revisions are actually visible. Record unmet demand separately from content changes. Repeated satisfied requests should remain cheap. Give concurrent demands fair service, explicit errors or an existing fallback without cycling old cached entries.

2. Carry captured inputs through budget selection. Validate ownership and revision before conditional oversize mutations, errors or success. Advance only through proven changes. Keep pending work on retry exhaustion.

3. Under one gate, either claim another pass or release publisher ownership and notify. Retain panic cleanup. Associate waiters with the outcome they need. Fan terminal errors out only to affected live requests.

## Risks / Trade-offs

Blindly invalidating every cache hit reintroduces repeated exports. Test sustained contention, unchanged hits, optional warmups and client observation after a failed publish.
