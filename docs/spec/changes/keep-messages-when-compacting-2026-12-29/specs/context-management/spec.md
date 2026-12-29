## ADDED Requirements

### Requirement: Messages outlast other content in structural compaction

Structural compaction SHALL NOT shorten or remove user or assistant messages
while the request fits the hard input budget. From the high watermark on it SHALL
reclaim, in this order, reasoning from earlier turns, optional content outside
the conversation, and tool results from earlier turns, and SHALL stop there even
when the low watermark is not reached.

When the request would still exceed the hard input budget, it SHALL shorten
messages until the request fits: assistant messages first, then user messages,
each oldest first, leaving the newest two turns alone. If that is not enough it
SHALL remove the oldest whole turns, and only then shorten messages of the newest
two turns. The current user input MUST stay whole.

#### Scenario: Long messages between the watermark and the budget

- **GIVEN** a conversation of long user messages past the high watermark with no
  large tool results
- **WHEN** a request is planned that fits the hard budget
- **THEN** every message is sent whole
- **AND** a later commit can reach the semantic summary trigger

#### Scenario: Tool results free the space

- **GIVEN** a conversation past the high watermark with large tool results from
  earlier turns
- **WHEN** a request is planned
- **THEN** those tool results are shortened
- **AND** no message is

#### Scenario: The hard budget is exceeded

- **GIVEN** a request that exceeds the hard budget after tool results are
  shortened
- **WHEN** compaction runs
- **THEN** old assistant messages are shortened before any user message
- **AND** older user messages before newer ones
- **AND** the messages of the newest two turns stay whole when older content
  suffices

### Requirement: A shortened message keeps its beginning and end

A message shortened by structural compaction SHALL keep its beginning and its end
with a marker between them that says text was left out. The compaction policy
SHALL hold a separate character bound for user messages, for assistant messages
and for tool results, with defaults of 4,000, 1,000 and 200.

#### Scenario: A long user message is shortened

- **GIVEN** a user message of 10,000 characters and the default bounds
- **WHEN** compaction shortens it
- **THEN** its first and last parts remain, 4,000 characters in total at most
- **AND** a marker stands between them

### Requirement: Earlier compactions are replayed unchanged

A request SHALL reproduce the content shortened by an earlier request of the
session byte for byte, so that the cached prefix survives. A session compacted
under an earlier policy revision MUST still resume, and its next request MAY
compact anew under the current policy.

#### Scenario: The next request after a compaction

- **GIVEN** a request that shortened tool results
- **WHEN** the next request of the same session is planned and nothing more must
  be reclaimed
- **THEN** it starts with the same bytes
