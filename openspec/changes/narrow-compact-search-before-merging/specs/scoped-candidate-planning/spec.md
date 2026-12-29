## Purpose

Reduce work before evaluating compact searches in a known folder.

## ADDED Requirements

### Requirement: Repeated directory resolution

Repeated scoped queries SHALL avoid repeated full sibling walks on hot wide parents under a documented memory budget while preserving authoritative resolution.

#### Scenario: Late child and miss

- **WHEN** successive queries address a late or missing directory in a wide mixed listing
- **THEN** warm lookup examines fewer siblings than repeated linear scans and preserves the same first matching directory or absence

#### Scenario: Generation replacement

- **WHEN** a parent is renamed, a volume is replaced or a directory moves during lookup
- **THEN** no result from the prior index resolves a scope in the new generation and old lookup state becomes reclaimable

### Requirement: Scope-first candidate selection

The planner SHALL restrict eligible ordered inputs before expensive merging where a recursive range is proven and SHALL bound planning scratch and cancellation work.

#### Scenario: Tiny subtree

- **WHEN** a scoped term and extension list have large global postings but very few local entries
- **THEN** candidate work is restricted to local slices or an equivalent scoped scan and matches exhaustive ordered IDs and truncation

#### Scenario: Exceptions and absent trigrams

- **WHEN** the request includes exceptional folds, pruned terms, repeated extensions or genuinely absent postings
- **THEN** all possible matches remain eligible, duplicates are removed and uncertain evidence uses a complete safe path

#### Scenario: Planning interruption

- **WHEN** a merge exceeds the scratch budget or cancellation arrives before evaluation
- **THEN** scratch stays within its limit and the request switches to an exact fallback or reports cancellation at a bounded checkpoint
