## Purpose

Reduce the resident and peak cost of compact index navigation.

## ADDED Requirements

### Requirement: Compact navigation footprint

The index SHALL reduce file-proportional navigation storage on file-heavy inputs while preserving traversal and scope semantics.

#### Scenario: Sparse directory population

- **WHEN** one million rows include 10 percent directories across multiple volumes
- **THEN** measured navigation bytes decrease and direct children, recursive ranges, roots and scope membership match the dense reference

#### Scenario: Dense and irregular input

- **WHEN** the input contains empty directories, orphaned parents, cycles or nearly all directories
- **THEN** every admitted record remains represented and incompatible inputs use a correct fallback or explicit build failure

### Requirement: Layout and cache fidelity

Any layout change SHALL preserve exact fields, checked cache compatibility and separately measured build and retained memory.

#### Scenario: Uncommon values

- **WHEN** names, sizes, IDs and timestamps span the supported ranges including nonzero high halves and unknown allocation
- **THEN** queries and saved then reopened results match the current representation without lossy conversion

#### Scenario: Old cache and pinned readers

- **WHEN** a previous cache is encountered while a reader holds the old generation through rebuild
- **THEN** incompatible data is rejected or safely converted, pinned results remain coherent and measurements include every live array and generation
