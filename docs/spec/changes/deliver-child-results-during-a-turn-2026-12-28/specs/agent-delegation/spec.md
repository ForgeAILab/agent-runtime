## ADDED Requirements

### Requirement: Ready child outcomes can join the serving turn

A host SHALL be able to enable delivery of ready child outcomes into the parent's
serving turn. While enabled, the runtime SHALL add every ready outcome, in the
existing deterministic order, after the tool results of a step commit and before
the next model request of that turn. The message SHALL have the content, size
budget and artifact references of a child-completion delivery, MUST NOT be a user
message, and MUST only append to what the turn already sent. It MUST NOT interrupt
a response in progress. The default SHALL be off.

#### Scenario: A child finishes while the parent works

- **GIVEN** a parent whose turn is running a tool while a child completes
- **WHEN** the tool's result commits
- **THEN** the next model request of the same turn carries the child's outcome
- **AND** earlier messages of the turn are unchanged

#### Scenario: Two children finish during one step

- **WHEN** two outcomes are ready at the same boundary
- **THEN** both are delivered there, in deterministic order

#### Scenario: The parent already gave its final answer

- **WHEN** a child completes after the turn's last model response
- **THEN** a child-completion turn delivers the outcome, as before

#### Scenario: The setting is off

- **WHEN** a child completes while the parent works
- **THEN** the outcome waits for the parent to become idle, as before

### Requirement: An outcome delivered during a turn is delivered once

The delivery message and the outcome's removal from automatic delivery MUST commit
together. If the turn ends or the process stops before that commit, the outcome
MUST stay ready; after it, no child-completion turn or later boundary SHALL deliver
the outcome again. An outcome that a tool call in the same step already returned
and acknowledged MUST NOT be added again. The outcome MUST stay available to host
inspection.

#### Scenario: The process stops before the commit

- **GIVEN** an outcome chosen for delivery at a boundary
- **WHEN** the process stops before the commit and the session is recovered
- **THEN** the outcome is delivered once afterwards

#### Scenario: The process stops after the commit

- **WHEN** the process stops after the commit and the turn is recovered
- **THEN** the recovered turn's history holds the outcome once
- **AND** nothing delivers it again

#### Scenario: The parent also read the result with a tool

- **GIVEN** a tool call in the step returned and acknowledged the outcome
- **WHEN** the step's results commit
- **THEN** the boundary adds no second copy

#### Scenario: The user stops the turn

- **WHEN** the turn is interrupted before the boundary
- **THEN** the outcome is delivered automatically once the parent is idle
