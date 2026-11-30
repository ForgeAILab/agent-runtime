## ADDED Requirements

### Requirement: Volatile harness state trails the conversation

The runtime SHALL NOT repeat harness state that changes during a turn, such as
the todo plan, while the request sends the history entry that already carries
it unchanged, and SHALL keep that entry from compaction for that request.
Otherwise the runtime SHALL contribute the state after the conversation
history. A revision SHALL NOT change the provider-visible request ahead of
history.

#### Scenario: A plan carried by its tool result is not repeated

- **GIVEN** a session whose `write_todos` result for the current plan revision
  is in the request
- **WHEN** the runtime plans the next provider request
- **THEN** the request carries the plan only through that tool result
- **AND** compaction neither bounds nor evicts that result or its call

#### Scenario: A plan whose result is gone trails the conversation

- **GIVEN** a session whose current plan revision's `write_todos` result was
  summarized away, or was bounded by an earlier compaction
- **WHEN** the runtime plans the next provider request
- **THEN** the plan is rendered after the conversation history

#### Scenario: A todo revision preserves the history prefix

- **GIVEN** a session whose todo plan is non-empty
- **WHEN** `write_todos` changes the plan between two provider requests
- **THEN** both requests render identical content through the end of the
  earlier request's conversation history

### Requirement: Provider-calibrated input estimates

A session planner SHALL scale the estimated size of each fragment that was in
the last attempt whose request matched its plan, up to the size it had then,
by the ratio between provider-reported input tokens and the planner's own
uncalibrated estimate for that attempt, so that budget and compaction decisions
track the provider's real counts. New content and growth SHALL keep the
uncalibrated estimate. The scale SHALL include a safety margin
toward overestimation and SHALL be bounded. Attempts with too few reported or
estimated tokens, with no reported input, or whose request diverged from its
plan SHALL NOT change the scale.

#### Scenario: A high estimator is corrected after one request

- **GIVEN** a session whose sizer estimated a request at 255,000 tokens
- **WHEN** the provider reports 174,000 input tokens for that request
- **THEN** the next plan's estimate is about 5% above 174/255 of its raw
  estimate
- **AND** compaction for that plan is decided against the scaled estimate

#### Scenario: A small request does not calibrate

- **GIVEN** a session with no calibration
- **WHEN** a provider attempt reports fewer than the minimum sample of input
  tokens
- **THEN** later plans use the uncalibrated sizer

### Requirement: Compaction decisions replay across requests

A session planner SHALL replay the compaction decisions behind its last
committed plan before compacting again. A fragment whose original content is
unchanged and still optional SHALL receive the identical replacement content
or remain evicted. The planner SHALL run a fresh compaction only when the
replayed set still exceeds the input budget. Replay that would fail compaction
validation SHALL fall back to a fresh compaction of the original fragments.

#### Scenario: Growing history keeps the compacted prefix

- **GIVEN** a committed plan that bounded tool results to fit the budget
- **WHEN** the next request adds one tool exchange and the replayed set fits
  the budget
- **THEN** the request renders the same bounded content for those tool results
- **AND** no additional fragment is bounded

#### Scenario: Replay still over budget compacts on top

- **GIVEN** a committed compaction memo
- **WHEN** the replayed set exceeds the input budget
- **THEN** a fresh structural compaction runs on the replayed set toward the
  low watermark
- **AND** the replayed decisions are kept in the result
