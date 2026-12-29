## ADDED Requirements

### Requirement: Opt-in lossless context memory

The default facade SHALL omit the LCM crate and coordinator, retain flat summaries
and read saved LCM data or report missing support. `lcm` SHALL enable integration.

#### Scenario: Flat host opens a session

- **WHEN** a default host resumes a session with LCM records
- **THEN** it behaves like a host without a coordinator, without losing records

### Requirement: Stable hashes across dependency alignment

The workspace SHALL use sha2 0.11 on Rust 1.88 without changing IDs or digests.

#### Scenario: Existing fingerprints

- **WHEN** the same bytes are hashed after upgrading
- **THEN** the persisted fingerprints still match byte for byte

## MODIFIED Requirements

### Requirement: Optional observability implementations

Core SHALL keep neutral events and observer hooks. Hosts supply sinks; the
workspace SHALL NOT ship `agent-runtime-obs` or a reference CLI.

#### Scenario: Observe a turn

- **WHEN** a host registers an `EventObserver`
- **THEN** it receives completion events without an `obs` feature

## REMOVED Requirements

### Requirement: Isolated command-line host package
### Requirement: CLI logic remains testable without process-global state
### Requirement: MCP-enabled CLI remains an isolated higher-MSRV leaf
### Requirement: CLI MCP verification remains hermetic by default
