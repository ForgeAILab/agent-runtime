## ADDED Requirements

### Requirement: Anthropic renders every in-place system run where it stands

The Anthropic adapter SHALL render each run of system messages after the first
non-system message where it stands, merged into one message: a `system`-role
message when it follows a message rendered with the `user` role, the model
accepts mid-conversation system messages, and the run is last or followed by
an assistant message; otherwise `<system-reminder>` text blocks appended to
that user message; and after an assistant message, a user message of
`<system-reminder>` text blocks. A note SHALL render the same bytes when it
closes a request and when it sits in history before the response. Cache
markers SHALL address canonical message positions and MUST NOT be placed on a
`system`-role message.

#### Scenario: A note in history keeps its bytes

- **GIVEN** a note that closed request A as a `system` message
- **WHEN** request B carries it before A's response
- **THEN** B renders it as the same `system` message at the same position

#### Scenario: A note before another user message

- **GIVEN** a system message between a tool result and a user message
- **WHEN** the adapter serializes the request
- **THEN** the note is a `<system-reminder>` block at the end of the tool-result message

### Requirement: In-place adapters keep a kept note's position and bytes

Every adapter that declares in-place trailing system placement SHALL render a
system message between conversation messages at that position, with the same
bytes it renders when the message closes the request. Responses and Chat
Completions SHALL render it as a `system` message.

#### Scenario: A kept note on Responses

- **GIVEN** a note that closed request A after the user message
- **WHEN** request B carries it before A's response
- **THEN** B's input begins with A's input unchanged
