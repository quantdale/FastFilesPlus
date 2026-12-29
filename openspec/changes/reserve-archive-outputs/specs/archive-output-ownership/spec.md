## Purpose

Keep archive creation, extraction and cleanup confined to output owned by one operation.

## ADDED Requirements

### Requirement: Exclusive destinations
Compression and extraction SHALL claim new output exclusively and fail safely when no name is available.

#### Scenario: Concurrent requests
- **WHEN** two operations request the same archive name or extraction folder concurrently
- **THEN** each successful operation owns a distinct output and neither truncates the other

#### Scenario: No free suffix
- **WHEN** all permitted names are already taken
- **THEN** the operation fails and every existing file and folder remains unchanged

#### Scenario: Output inside input
- **WHEN** a selected directory contains the proposed ZIP destination or is that destination
- **THEN** compression fails before opening the output

### Requirement: Safe extraction and rollback
Extraction SHALL reject conflicting file entries and cleanup SHALL preserve all unrelated outputs on validation failure, write failure or cancellation.

#### Scenario: Duplicate target
- **WHEN** ZIP or TAR entries resolve to the same file on the destination filesystem or a file blocks a required directory
- **THEN** the extraction fails explicitly without overwriting a file or claiming full success

#### Scenario: Race before creation
- **WHEN** a competing directory with a sentinel exists at the candidate name and ZIP validation fails
- **THEN** the sentinel survives and the caller receives failure

#### Scenario: Cancellation after writes
- **WHEN** a valid ZIP, TAR, compressed TAR or gzip operation is cancelled during output
- **THEN** only its owned partial output is removed or a cleanup failure is reported
