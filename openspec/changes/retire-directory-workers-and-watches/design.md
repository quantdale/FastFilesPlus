## Context

Static review of `747eb00`. Recheck the named paths on the current branch. See the capability scenarios for verification.

- Z1 · High, race. `crates/ff-engine/src/ui_server.rs:1105–1124,2083–2129` removes watches before joining directory workers. Pause at AfterInsertBeforeWatchRegister, start stop, then resume. A late watch can survive the only sweep and retain the server through its callback.

- Z2 · Retention. `crates/ff-engine/src/main.rs:523–568` captures strong server references in volume and crawler callbacks. The server owns both producers (`crates/ff-engine/src/ui_server.rs:841–843`). The producer stops at `crates/ff-engine/src/volume_session_manager.rs:340–359` and `crates/ff-engine/src/background_crawler.rs:508–520` do not clear these callbacks. This can keep a stopped graph alive in-process. A normal process exit masks the retention.

- Z3 · High, race. `crates/ff-engine/src/directory_watcher.rs:406–422` transfers an existing watch to any arriving token. An older registration finishing after a newer one can overwrite its slot and then remove it on a failed owner check. `crates/ff-engine/src/ui_server.rs:2223–2258` also removes watches by subtree after unlocking, potentially sweeping a new post-release owner.

- Z4 · Medium. `crates/ff-engine/src/ui_server.rs:1059–1071,1852–1892,2079` tolerates zero directory workers, retains only the latest requesting client for queued duplicates and silently evicts the oldest request at capacity. Shared successful publication does not cover every targeted error or dropped request.

## Goals / Non-Goals

Protect lifecycle and subscriber ownership beyond D’s cached-row freshness. Do not hold the global watch table during slow opens or joins.

## Decisions

1. Stop admission, invalidate pending registrations, quiesce workers, then drain all owned watches. Use weak callback captures or explicit disconnect on every stop and startup rollback. Verify last-owner release independently of process exit.

2. Serialize conditional ownership transfer for the same path, retire only tokens covered by release and preserve newer registrations. A post-install stale check alone can destroy the newer watch.

3. Track bounded demand from each requesting client, report failure or schedule retry on displacement and handle zero worker startup explicitly.

## Risks / Trade-offs

Waiting for callbacks while holding server locks can hang stop → use barriers at registration, promotion and release and perform blocking cleanup outside shared locks.
