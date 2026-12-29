## ADDED Requirements

### Requirement: MCP audio content

MCP SHALL translate audio to canonical data URLs within the image byte and count limits.

#### Scenario: Bounded result

- **WHEN** a result includes accepted and over-limit clips
- **THEN** it carries the accepted audio in order and explains omissions without payloads
