## Context

Static review of `217244d`. The following findings have source evidence and await runtime verification.

- C1 · High. `crates/ff-engine/src/background_crawler.rs:293–340,381–405,509–515,574–592,726–747` ignores seed, batch and completion write results. A failed batch is cleared. The deep pass suppresses entries from shallow-visited directories (555–570,667), so it may never retry them. The drive still enters the 30-minute completion table (44,446–449).
- C2 · High. Open failure skips a directory (543–548), any failed page read ends enumeration (591–593), and malformed page handling breaks out locally (597–618). Even a root failure can lead to true at 747. Directory visitation precedes complete enumeration.
- C3 · Medium, conditional on zero or wide IDs. The synthetic counter starts over on each BFS (502,657–662). Profile, root and deep walks can assign the same volume-local ID to different entries or change the parent reference of an existing child (550–564,669–673,722).

## Goals / Non-Goals

Keep fast profile discovery, bounded two-drive scheduling, reparse avoidance and pause responsiveness. A permanently inaccessible child must not force a tight full-drive retry loop.

## Decisions

1. Separate cycle detection from confirmed coverage. Carry a drive outcome across seed, shallow and deep work. Credit coverage only after enumeration and every associated batch commit. Replay uncertain directories idempotently. Check completion persistence before cooling down.

2. Classify normal end, excluded subtree, partial child, fatal root, interruption and store failure. Retain useful committed rows, expose partial state, and retry transient failures with capped backoff. Do not prune unseen data on incomplete coverage.

3. Prefer native stable identities. For unsupported IDs use a collision-checked persistent volume mapping shared across phases or mark coverage partial when identity cannot be represented safely. A single global counter would still diverge after restart.

## Risks / Trade-offs

Tracking coverage can increase retained state → bound it per attempt and discard on configuration change. Simulate wide IDs and reordered walks without touching real drives.
