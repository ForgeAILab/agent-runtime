## ADDED Requirements

### Requirement: Anthropic renders trailing system notes in place

The Anthropic adapter SHALL declare in-place trailing system placement in its
cache contract. When the canonical request ends with one or more system
messages after at least one other message, the adapter SHALL render that run,
merged into one message, where it stands. After a message rendered with the
`user` role it SHALL be a `system`-role message when the model accepts
mid-conversation system messages, and otherwise text blocks wrapped in
`<system-reminder>` appended to that user message. After an assistant message
it SHALL be a user message of `<system-reminder>` text blocks, so the request
never ends with an assistant message. A host MAY override the model inference.
System messages before the first conversation message SHALL stay in the
top-level `system` field; system messages between conversation messages are
covered by `keep-sent-notes-in-place`, released with this change. The
adapter MUST NOT place a cache marker on the rendered note. Adapters that
render every system message where it stands (Responses, Chat Completions)
SHALL declare the same placement.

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

#### Scenario: A goal continuation note follows an assistant message

- **GIVEN** a request whose closing system note follows an assistant message
- **WHEN** the adapter serializes the request
- **THEN** the last entry in `messages` is a user message holding the note as
  a `<system-reminder>` text block
- **AND** the top-level `system` field does not contain it

#### Scenario: A leading system message stays in the system field

- **GIVEN** a request that starts with a system message before any user message
- **WHEN** the adapter serializes the request
- **THEN** that message is in the top-level `system` field
