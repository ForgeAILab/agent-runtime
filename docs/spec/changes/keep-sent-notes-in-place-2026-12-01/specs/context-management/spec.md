## ADDED Requirements

### Requirement: A sent closing note stays where it was sent

The runtime planner SHALL, when the provider's cache contract declares
in-place trailing system placement, record the system notes that close each
request crossing the provider boundary, with the history position its response
takes. It SHALL record a closing run only when every note in it is `Public`,
and then the whole run. Once history holds an assistant message at that position, every later
request SHALL render those notes, unchanged and in order, immediately before
that message, in the response's conversation group and cache class. Notes
whose response is no longer at that position, or whose response changed, MUST
NOT be rendered. A closing note whose text equals the latest rendered copy of
the same fragment SHALL be omitted from the tail. A note whose request did not
yield a committed response MUST NOT be recorded. The record SHALL be
redaction-safe session state, SHALL survive resume through a store that keeps
only redaction-safe state, and MUST NOT change checkpoint revisions.

#### Scenario: A budget notice is not moved by the next request

- **GIVEN** request A closes with a budget notice after a tool result
- **AND** the model's response to A is appended to history
- **WHEN** the runtime plans request B
- **THEN** the notice sits between that tool result and the response
- **AND** B's prefix through the response equals A's request plus the response

#### Scenario: An unchanged note is not repeated

- **GIVEN** a todo plan note sent at the end of request A, unchanged for request B
- **WHEN** the runtime plans request B
- **THEN** the plan appears once, at its place in A

#### Scenario: A changed note is appended

- **GIVEN** a budget notice whose remaining count changed after request A
- **WHEN** the runtime plans request B
- **THEN** A's copy stays in place and the new text closes request B

#### Scenario: A run with a sensitive note moves as before

- **GIVEN** request A closes with a public budget notice and a sensitive goal progress note
- **WHEN** the runtime plans request B
- **THEN** neither note is kept in A's place
- **AND** the closing run of B carries both notes again

#### Scenario: The record survives a plaintext store

- **GIVEN** a kept note and a host store that drops state that is not redaction-safe
- **WHEN** the session is saved, reloaded and continued
- **THEN** the first request after resume extends the last request before it

#### Scenario: A failed attempt records nothing

- **GIVEN** a request whose attempt failed before a response was appended
- **WHEN** the runtime retries
- **THEN** no note from the failed attempt is rendered in history

### Requirement: In-place system messages are positional

Every system message after the first non-system message SHALL be treated as
rendered where it stands when the provider's cache contract declares in-place
trailing system placement: it MUST NOT count as a leading system
block, and a changing one MUST NOT clear the provider boundary. A stable
in-place system message that no stable non-system message follows SHALL make
the boundary absent.

#### Scenario: A sealed note keeps the history marker

- **GIVEN** sealed history with a note before a sealed response and new input
- **WHEN** the planner derives the boundary for an in-place provider
- **THEN** the stable prefix covers the history through the response
