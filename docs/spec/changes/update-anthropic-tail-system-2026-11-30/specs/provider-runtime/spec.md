## ADDED Requirements

### Requirement: Anthropic renders trailing system notes in place

The Anthropic adapter SHALL declare in-place trailing system placement in its
cache contract. When the canonical request ends with one or more system
messages that follow a message rendered with the `user` role, the adapter
SHALL render that run, merged into one message, after the user message: as a
`system`-role message when the model accepts mid-conversation system messages,
and otherwise as text blocks wrapped in `<system-reminder>` appended to that
user message. A host MAY override the model inference. System messages
anywhere else SHALL stay in the top-level `system` field. The adapter MUST NOT
place a cache marker on the rendered note.

#### Scenario: A budget notice follows tool results

- **GIVEN** a request whose last canonical message is a tool result followed
  by a changing system notice
- **AND** a model that accepts mid-conversation system messages
- **WHEN** the adapter serializes the request
- **THEN** the notice is the last entry in `messages`, with role `system`
- **AND** the top-level `system` field does not contain it
- **AND** the history marker stays on the tool-result message

#### Scenario: The model does not accept mid-conversation system messages

- **GIVEN** the same request for a model without mid-conversation system
  support
- **WHEN** the adapter serializes the request
- **THEN** the notice is a `<system-reminder>` text block at the end of the
  last user message

#### Scenario: A system note follows an assistant message

- **GIVEN** a request whose system note follows an assistant message
- **WHEN** the adapter serializes the request
- **THEN** the note is placed in the top-level `system` field
