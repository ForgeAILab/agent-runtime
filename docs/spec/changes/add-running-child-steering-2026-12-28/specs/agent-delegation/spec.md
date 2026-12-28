## ADDED Requirements

### Requirement: A running child accepts steering from its parent

The runtime SHALL expose a host-invoked operation that sends input to a running
child's active turn, addressed by child ID. It SHALL be authorized as the
delegation operation `delegation.steer` before it touches the child, and SHALL
then follow the turn-steering rules for admission, limits, safe boundaries, and
disposition. An accepted steer SHALL return the stable steer receipt, SHALL NOT
count as a new child turn, and SHALL NOT change the child's specification,
limits, state, or any earlier outcome. The operation MUST NOT start a turn, and
a child that cannot take the input SHALL be refused with a structured reason
that returns the input to the caller.

#### Scenario: A steer reaches a child between tool calls

- **GIVEN** a running child is executing a tool
- **WHEN** the host steers that child
- **THEN** the operation returns a steer receipt
- **AND** the child's next provider request in the same turn contains the input
  after the tool result
- **AND** the child completes once, with its turn count unchanged by the steer

#### Scenario: The child is idle

- **GIVEN** a child finished its task and is idle
- **WHEN** the host steers it
- **THEN** the operation is refused as having no active turn and returns the
  input
- **AND** no child turn starts

#### Scenario: The child finishes first

- **GIVEN** a child's turn ends while the host submits a steer
- **WHEN** admission checks the child's current turn
- **THEN** the steer is either accepted by that turn or refused with the input
  returned
- **AND** it is never queued as a later turn

#### Scenario: The child cannot be steered

- **GIVEN** a stopped or interrupted child, or one whose turn is served by an
  external agent
- **WHEN** the host steers it
- **THEN** the operation is refused with a reason that names that condition

#### Scenario: Policy denies the steer

- **GIVEN** the composed authorization path denies `delegation.steer`
- **WHEN** the host steers a running child
- **THEN** the runtime returns a structured denial
- **AND** the child receives nothing
