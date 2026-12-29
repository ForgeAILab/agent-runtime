## ADDED Requirements

### Requirement: Messages outlast other content in structural compaction

Structural compaction SHALL NOT change a request that fits the hard input budget.
When a request exceeds it, structural compaction SHALL reclaim, in this order,
reasoning from earlier turns, optional content outside the conversation, and tool
results from earlier turns, down to the low watermark where they suffice. It SHALL
NOT shorten or remove a message when that already makes the request fit.

When the request would still exceed the hard input budget, it SHALL shorten
messages until the request fits: assistant messages first, then user messages,
each oldest first, leaving the newest two turns alone. If that is not enough it
SHALL remove the oldest whole turns, then shorten messages of the newest two turns,
and at last remove those turns as well, the older one first. A request SHALL fail only
when its required content alone does not fit. The current user input MUST stay whole.

#### Scenario: The request still fits

- **GIVEN** a conversation past the high watermark with long user messages and
  large tool results
- **WHEN** a request is planned that fits the hard budget
- **THEN** every message and every tool result is sent whole
- **AND** a later commit can reach the semantic summary trigger

#### Scenario: Tool results free the space

- **GIVEN** a conversation with large tool results from earlier turns
- **WHEN** a request is planned that exceeds the hard budget
- **THEN** those tool results are shortened until the low watermark is reached
- **AND** no message is

#### Scenario: The hard budget is exceeded

- **GIVEN** a request that exceeds the hard budget after tool results are
  shortened
- **WHEN** compaction runs
- **THEN** old assistant messages are shortened before any user message
- **AND** older user messages before newer ones
- **AND** the messages of the newest two turns stay whole when older content
  suffices

#### Scenario: The newest turns alone do not fit

- **GIVEN** two earlier turns of many short messages that exceed the budget together
  with the current input
- **WHEN** compaction runs
- **THEN** the older of the two turns is removed
- **AND** the request is sent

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

### Requirement: The summary trigger and the overflow share one count

The semantic summary coordinator SHALL measure context pressure by the planner's
count of the last request when that is higher than the provider's, raising the
session's opening cost in the same proportion. A lower planner count MUST NOT delay
the trigger.

#### Scenario: The planner counts more than the provider

- **GIVEN** an input budget of 26,000 tokens and a trigger share of 85 percent
- **AND** a last request that the planner counted as 23,801 tokens and the provider
  as 18,909
- **WHEN** the turn commits
- **THEN** a summary is produced
- **AND** no message has been shortened before it
