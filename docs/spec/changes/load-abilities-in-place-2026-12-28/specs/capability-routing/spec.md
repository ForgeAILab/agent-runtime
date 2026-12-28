## ADDED Requirements

### Requirement: Abilities load in place where the prefix must not change

A provider SHALL declare whether abilities loaded after the first request rebuild
the request's prefix or load in place. With in-place loading, `tools` and the
system prompt MUST stay byte-identical from the first request of a session until
compaction or a model or profile change rebuilds the request, across turns and
session resume. The call that loads an ability SHALL return, in its own result,
each loaded tool's name, description and input schema, or each skill's
instructions. A rebuild SHALL place the loaded abilities where they would have been
had they been active from the start.

#### Scenario: A tool loads mid-session

- **GIVEN** a session on an in-place provider that has made several requests
- **WHEN** the model activates a tool
- **THEN** the result holds the tool's description and input schema
- **AND** the next request equals the previous one plus appended messages

#### Scenario: A skill loads mid-session

- **WHEN** the model activates a skill on an in-place provider
- **THEN** the result holds the skill's instructions
- **AND** the system prompt does not change

#### Scenario: Compaction after a load

- **GIVEN** a tool loaded in place
- **WHEN** compaction rebuilds the request
- **THEN** the tool is in `tools` and the model can call it by its own name

#### Scenario: Resume after a load

- **GIVEN** a session that loaded a tool in place and was then closed
- **WHEN** it is resumed on the same provider and model
- **THEN** the next request repeats the earlier `tools` and messages
- **AND** the loaded tool can still be called

#### Scenario: A provider that rebuilds

- **WHEN** the model activates a tool on any other provider
- **THEN** the tool is added to `tools` as before

### Requirement: registry.call runs a loaded tool as itself

`registry.call` SHALL take a tool id and an arguments object and run that tool.
The runtime MUST apply the named tool's own argument validation, policy, approval,
hooks, effects, deadlines, output limits and events, as if the model had called it
by name. Canonical history SHALL keep the call as the model wrote it. A tool that
is not loaded, not authorized, or protected by the registry MUST be refused
without running, with the same message for an unknown and an unauthorized id.

#### Scenario: Approval names the real tool

- **WHEN** the model calls `web_fetch` through `registry.call`
- **THEN** the approval request and the tool events carry `web_fetch` and its own
  arguments
- **AND** the next request repeats the model's `registry.call` unchanged

#### Scenario: Arguments do not match

- **WHEN** the arguments do not match the tool's input schema
- **THEN** nothing runs, and the error names the offending field

#### Scenario: A tool that was never loaded

- **WHEN** the model names an authorized tool that is not loaded
- **THEN** nothing runs, and the error says to load it first

#### Scenario: Restart during a call

- **GIVEN** a `registry.call` was prepared or awaiting approval when the process
  stopped
- **WHEN** the session is recovered
- **THEN** recovery treats it exactly as a direct call of the named tool

### Requirement: Search returns what is needed to call

On an in-place provider, `registry.search` SHALL load and return the full schema
when the query names one authorized tool exactly or yields a single match. A
broader search SHALL list matches without schemas.

#### Scenario: One clear match

- **WHEN** the model searches for `web_fetch`
- **THEN** the result holds its schema and the model can use `registry.call` next

#### Scenario: Several matches

- **WHEN** a search yields several tools
- **THEN** the result lists them without schemas and loads none of them
