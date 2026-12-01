## MODIFIED Requirements

### Requirement: Explicit provider boundaries are exact or absent

The context planner SHALL derive explicit provider cache boundaries beside the
canonical request rendering. When provider lane reordering would place a
changing tool or system block before a nominally stable later lane, Runtime
MUST emit no explicit marker and MUST suppress the provider read expectation
for that request. A changing system block that trails every non-system message
and follows a user or tool-result message SHALL NOT count as reordered when
the provider's cache contract declares in-place trailing system placement; it
MUST NOT be counted in the stable prefix. An unmarked request MUST NOT
establish a provider-cache baseline for a later request. Runtime MUST NOT
attach a full CacheIdentity to evidence for a smaller marked prefix. Stable
content that the selected adapter cannot represent on its provider wire MUST
likewise suppress the marker, expectation, and future provider baseline rather
than silently counting dropped content.

#### Scenario: Changing tool precedes stable system on provider wire

- **GIVEN** a structural plan has a stable system/history prefix and a changing
  tool schema
- **AND** the provider renders every tool before system and history
- **WHEN** Runtime derives the explicit cache boundary
- **THEN** the request carries no cache marker
- **AND** structural local reuse remains separate from an absent provider read
  expectation

#### Scenario: A trailing note keeps the boundary when rendered in place

- **GIVEN** a structural plan has stable system and sealed history, the
  current user input, and a changing tail system note
- **AND** the provider's cache contract declares in-place trailing system
  placement
- **WHEN** Runtime derives the explicit cache boundary
- **THEN** the boundary keeps the stable tools, system, and history
- **AND** the request keeps its cache identity and read expectation

#### Scenario: A trailing note hoisted by the provider still clears the boundary

- **GIVEN** the same plan for a provider that hoists system blocks
- **WHEN** Runtime derives the explicit cache boundary
- **THEN** the request carries no cache marker

#### Scenario: Unmarked request cannot seed the next expectation

- **GIVEN** request A suppresses its explicit marker because its stable prefix
  is not exactly representable on the provider wire
- **AND** request B later removes the changing or unsupported material and can
  represent an exact boundary
- **WHEN** Runtime plans request B
- **THEN** request A is not treated as a provider-cache predecessor
- **AND** request B carries no positive read expectation derived from request A
