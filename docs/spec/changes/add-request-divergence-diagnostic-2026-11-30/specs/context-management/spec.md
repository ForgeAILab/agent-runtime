## ADDED Requirements

### Requirement: Request divergence is observable

The runtime SHALL report, for every provider request that has a predecessor in
its session, where the request first differs from that predecessor, comparing
every plan segment in plan-segment order regardless of cache class. The
predecessor SHALL be the last plan that crossed the provider boundary, or the
restored previous cache plan after a resume. The report SHALL carry the change
kind, the shared-prefix segment count and estimated tokens, the predecessor's
segment count, the first divergent fragment's kind, and its ID when the ID
passes the safe-identifier projection used for `first_changed_fragment`. The
report MUST NOT change cache identity, plan fingerprints, provider wire output,
canonical cache metrics, or checkpoint revisions.

#### Scenario: A tool loop request appends to the previous one

- **GIVEN** a request whose segments start with every segment of the previous
  request, unchanged and in order
- **WHEN** the runtime plans and sends it
- **THEN** the divergence change kind is `appended`
- **AND** the shared prefix is every segment of the previous request

#### Scenario: Compaction bounds an earlier tool result

- **GIVEN** a request in which compaction bounded a tool result that the
  previous request sent in full
- **WHEN** the runtime plans and sends it
- **THEN** the divergence change kind is `changed`
- **AND** the first divergent fragment kind is `tool_result`
- **AND** the shared prefix ends before that tool result

#### Scenario: A tail fragment precedes new history

- **GIVEN** a previous request that ended with a tail-lane fragment
- **WHEN** the next request appends history ahead of that fragment
- **THEN** the shared prefix ends at that fragment's position
- **AND** the first divergent fragment kind is that fragment's kind

#### Scenario: An activation adds a tool schema

- **WHEN** a request advertises a tool the previous request did not
- **THEN** the divergence change kind is `inserted`
- **AND** the first divergent fragment kind is `tool_schema`

#### Scenario: No predecessor

- **WHEN** a request is the first of its session and no previous cache plan
  was restored
- **THEN** no divergence is reported

#### Scenario: The divergent fragment ID is unsafe for telemetry

- **WHEN** the first divergent fragment's ID fails the safe-identifier
  projection
- **THEN** the report omits the ID and keeps the change kind, the fragment
  kind, and the counts

### Requirement: Budget rescue evicts to the compaction target

Conversation-group eviction SHALL continue until the request fits the
compaction target (the low watermark, or the input budget when that is lower)
when the structural compaction stages leave a request over its input budget.

#### Scenario: Structural stages are exhausted under a cap

- **GIVEN** a session whose eligible tool results are all already bounded and
  whose request exceeds the input budget
- **WHEN** the runtime compacts for the budget
- **THEN** conversation groups are evicted until the request fits the low
  watermark
- **AND** the next request that adds less than the gap between the low
  watermark and the input budget is not compacted
