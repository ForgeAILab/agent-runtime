## ADDED Requirements

### Requirement: One process owner per launch

Command providers, CLI agents and stdio MCP SHALL use process-wrap 10 for a
private Unix process group or Windows job. Cleanup MUST terminate the group
and reap the child without signalling a reused identifier. The leader's exit
code or signal MUST retain its existing meaning.

#### Scenario: Leader exits first

- **GIVEN** a descendant still holds an output pipe
- **WHEN** cancellation, deadline, drop or shutdown ends the operation
- **THEN** cleanup stops the descendant without waiting for EOF first

#### Scenario: Cleanup runs again

- **WHEN** a completed launch is dropped after reaping
- **THEN** it sends no further signal to the old process group number
