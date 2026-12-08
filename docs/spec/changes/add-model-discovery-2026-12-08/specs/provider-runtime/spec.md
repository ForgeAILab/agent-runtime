## ADDED Requirements

### Requirement: Trusted vendor metadata

The provider crate SHALL expose a static table of vendor IDs, names,
protocols, default base URLs, optional key URLs, and model listing support.
Preset constructors SHALL use the table for URLs. The crate SHALL support
looking up the table by vendor ID and by configured base URL origin.

#### Scenario: A host configures a known vendor

- **WHEN** the host looks up the origin of a preset's configured base URL
- **THEN** it finds that vendor's metadata
- **AND** the URL comes from trusted preset data or explicit host configuration

### Requirement: Bounded provider model discovery

The provider crate SHALL discover models through an injected origin-bound GET
transport outside the turn path. Chat Completions and Responses SHALL use
Bearer authentication. Anthropic SHALL use its API key and version headers
and follow cursor pages. Gemini SHALL use its API key header, follow page
tokens, and retain models supporting `generateContent` with their display
names and reported input and output caps.

#### Scenario: A paginated list requires eleven requests

- **WHEN** the tenth page still advertises more results
- **THEN** discovery returns a structured failure without sending an eleventh request

#### Scenario: A provider rejects the key

- **WHEN** a provider returns HTTP 401 or 403
- **THEN** discovery returns an authentication error without exposing credential material

#### Scenario: A response exceeds its bounds

- **WHEN** a discovery response exceeds 4 MiB or the request deadline expires
- **THEN** discovery returns an error without exposing the body or credentials
