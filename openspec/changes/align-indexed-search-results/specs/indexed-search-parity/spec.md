## Purpose

Return the same ordered hits for the same visible data across compact and live indexed search.

## ADDED Requirements

### Requirement: Consistent top results
All search paths SHALL return the same ordered identities and truncation flag as exhaustive matching and canonical sorting for every supported sort and direction.

#### Scenario: Path conflicts with name
- **WHEN** ascending Path has limit one and the only matches are `C:\A\z.txt` and `C:\Z\a.txt`
- **THEN** the first folder wins and truncation is true, with the opposite folder winning in descending order

#### Scenario: Unknown allocation
- **WHEN** a known positive allocation competes with an unknown value represented by zero
- **THEN** known allocation ranks first in either direction

#### Scenario: Tied and broad results
- **WHEN** relevance, numeric or name sort has ties across multiple folders and volumes with more hits than the limit
- **THEN** serial, parallel, rebuilt and live results agree on order, identity and truncation, including word boundaries and descending relevance

### Requirement: Conservative filtering
Search acceleration SHALL preserve the membership of the configured regex matcher for both positive and negated expressions.

#### Scenario: Extended mode
- **WHEN** the expression `(?x)foo#comment` is tested against `foo.txt`
- **THEN** the positive query includes the file and the negated query excludes it

#### Scenario: Complex patterns
- **WHEN** patterns use escaped punctuation, nested classes, optional terms, inline flags or Unicode
- **THEN** results agree with evaluation without prefilters on the same filenames
