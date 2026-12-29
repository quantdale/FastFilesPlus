## Purpose

Protect user data when a long-path transfer fails or a history action encounters a conflict.

## ADDED Requirements

### Requirement: Complete copies before cleanup
Long-path transfers SHALL report incomplete enumeration or unsupported links as failures and SHALL preserve all source entries before the copy phase succeeds.

#### Scenario: Failed first read
- **WHEN** the initial enumeration of a nested directory fails with access denied during a cross-volume move
- **THEN** the source tree stays intact, the failed path is reported and no move is recorded as successful

#### Scenario: Reparse directory
- **WHEN** an unsupported directory junction occurs in the transfer
- **THEN** the operation leaves the link and its target intact and reports the unsupported item

#### Scenario: Cleanup races
- **WHEN** a new file appears under the source or a copied file is replaced before cleanup
- **THEN** uncopied or changed entries remain untouched and the operation reports incomplete cleanup

#### Scenario: Empty directory
- **WHEN** a genuinely empty ordinary directory is transferred without error
- **THEN** the destination directory exists and the operation succeeds

### Requirement: History reflects actual outcomes
Each terminal undo or redo SHALL transfer only confirmed reversible changes between stacks and retain safe retries for unperformed items.

#### Scenario: All restores skipped
- **WHEN** the user skips all conflicts during undo of a recycled deletion
- **THEN** undo remains available and no new redo can delete the conflicting files

#### Scenario: Partial batch
- **WHEN** one move is undone and a second is skipped or fails
- **THEN** redo affects only the first and the second remains independently retryable

#### Scenario: Keep Both and repeated recycling
- **WHEN** an item is restored under an alternate name, recycled again and restored again
- **THEN** each action follows the actual restored file and newest recycle identity, leaving the original occupant intact
