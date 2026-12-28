## MODIFIED Requirements

### Requirement: Reasoning history is replayed only where it is valid

The runtime SHALL record on each reasoning part it commits to canonical
history the provider and model that produced it. When it builds a provider
request it SHALL decide in one projection step, before context and cache
planning, which stored reasoning parts the request carries, and SHALL omit a
reasoning part when either of these holds:

- its recorded producer differs from the request's provider or model,
  wherever the part sits in history; or
- it carries no signature, belongs to a turn earlier than the active one, and
  either has no recorded producer or the provider's wire cannot carry unsigned
  reasoning.

The Chat Completions adapter SHALL carry unsigned reasoning from earlier turns
unless its configuration turns that off for an endpoint that rejects it. Turning
reasoning off or changing its effort MUST NOT remove reasoning already sent.

Every other reasoning part SHALL be sent. A reasoning part with no recorded
producer MUST NOT be treated as foreign: when signed it is sent, and when
unsigned it is sent only inside the active turn. The rule applies equally to
reasoning nested in a tool result. The projection MUST NOT change canonical
history, and an omitted part or message MUST NOT change the index by which
later history is addressed. A request from which nothing is omitted MUST be
byte-identical to the request built from canonical history directly.

An assistant message left with no content by the projection MUST NOT reach
the provider as an empty assistant message: it is omitted from the request
when the provider's wire requires assistant content, and otherwise dropped by
the adapter when it renders the wire.

#### Scenario: Continuing on another provider

- **GIVEN** a session whose earlier turn holds signed reasoning from
  provider A
- **WHEN** the next turn is sent to provider B
- **THEN** the request to B carries none of A's reasoning parts or signatures
- **AND** the earlier turn's text and tool calls are still in the request

#### Scenario: Same provider and model

- **GIVEN** a session whose reasoning was all signed and produced by the
  current provider and model
- **WHEN** the next request is built
- **THEN** it is byte-identical to the request built from canonical history

#### Scenario: Switching back

- **GIVEN** signed reasoning from provider A was omitted while the session
  ran on B
- **WHEN** the session returns to A with the same model
- **THEN** A's reasoning is sent again with its signatures

#### Scenario: A new turn on a Chat Completions endpoint

- **GIVEN** an earlier turn holds unsigned reasoning recorded from the current
  provider and model
- **WHEN** the user's next message is sent, at the same or another effort
- **THEN** the request repeats the earlier messages unchanged, with that
  reasoning
- **AND** only adds messages after them

#### Scenario: Unsigned reasoning on a wire that carries only signed reasoning

- **GIVEN** an earlier turn holds unsigned reasoning
- **WHEN** a later request is built for an adapter that carries only signed or
  encrypted reasoning
- **THEN** the request carries none of that reasoning
- **AND** canonical history still holds it

#### Scenario: Unsigned reasoning of unknown origin

- **GIVEN** an earlier turn holds unsigned reasoning with no recorded producer
- **WHEN** a later request is built for any provider
- **THEN** the request carries none of that reasoning

#### Scenario: Unsigned reasoning inside the active turn

- **GIVEN** the active turn produced unsigned reasoning and a tool call on
  the current provider and model
- **WHEN** the tool-call continuation request is built
- **THEN** the request carries that reasoning

#### Scenario: Signed reasoning recorded before provenance existed

- **GIVEN** a signed reasoning part with no recorded producer
- **WHEN** any request is built
- **THEN** the part is sent

#### Scenario: A message holding only omitted reasoning

- **GIVEN** an assistant message whose only content is reasoning the
  projection omits
- **WHEN** the request is rendered for any provider
- **THEN** the wire carries no empty assistant message
- **AND** later history keeps its indices

#### Scenario: Continuing on Gemini after another provider's tool calls

- **GIVEN** an earlier turn on another provider made tool calls
- **WHEN** the session continues on a Gemini model with reasoning enabled
- **THEN** a turn that ended with an answer is sent with those calls unsigned
- **AND** a turn that stopped before answering, and unsigned steps in the
  active continuation, lead each step with Gemini's
  `skip_thought_signature_validator` placeholder
