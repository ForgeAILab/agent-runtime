## ADDED Requirements

### Requirement: Audio on Responses

Responses SHALL send planned clips as `input_audio` with `audio_url`.
Other adapters MUST render a placeholder rather than fail.

#### Scenario: User and tool audio

- **WHEN** a user and a function result both carry clips
- **THEN** Responses includes them in user content and the function output list respectively
