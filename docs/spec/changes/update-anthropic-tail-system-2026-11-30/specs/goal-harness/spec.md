## MODIFIED Requirements

### Requirement: Goal context and events derive from canonical state

While a goal exists, the harness SHALL contribute two bounded versioned
context fragments and privacy-safe typed goal projections derived from
canonical component state. The memory fragment SHALL carry the goal's
identity, objective, status, token budget, stopped reason, and tool policy; it
SHALL be cache-stable and MUST change only when one of those fields changes.
The progress fragment SHALL trail the conversation and carry usage, remaining
budget evidence, and the last update time. No-goal sessions MUST receive no
goal context, state event, or inferred objective.

#### Scenario: Active goal is planned

- **GIVEN** a valid current goal exists
- **WHEN** the harness builds context
- **THEN** the memory fragment contains bounded identity, objective, status,
  budget, and tool policy
- **AND** the progress fragment trails the conversation with usage and budget
  evidence
- **AND** the context planner budgets and fingerprints both normally

#### Scenario: Usage changes between requests

- **GIVEN** an active goal whose reported usage grew since the previous request
- **WHEN** the harness builds context
- **THEN** the memory fragment is byte-identical to the previous request's
- **AND** only the progress fragment changes

#### Scenario: Tool mutation is discarded

- **GIVEN** a goal tool produced a candidate mutation in a turn that did not
  commit
- **WHEN** clients inspect durable state and replayable events
- **THEN** the prior goal remains authoritative
- **AND** no committed goal update represents the discarded mutation
