## MODIFIED Requirements

### Requirement: Semantic summarization responds to context pressure

Flat summaries SHALL use planned input pressure (default 85%) between steps and after turns, not turn counts. Cuts MUST close all calls. Keep the active user, newest earlier users within 20k tokens and recent exchanges within max(20k, 10% of input) by default, always retaining the latest exchange.

#### Scenario: One long round
- **WHEN** a round crosses the threshold twice
- **THEN** commit each new projection before sending, preserving parallel exchanges, steering and identical replay until the next cut
- **AND** structurally trim only if still necessary

## ADDED Requirements

### Requirement: Bounded flat summary attempts

Attempts SHALL respect cancellation and deadline, report reason, coverage and before/after counts in events and usage, and back off after failure. Hosts MAY request a lower trigger and purpose at an idle boundary.

#### Scenario: Model handoff
- **WHEN** a host requests compaction for a smaller window
- **THEN** return the protected result without requiring a new turn

#### Scenario: Timeout
- **WHEN** the summary model hangs
- **THEN** report the try number and retry only after another 5% of input budget growth, at most three tries per round, as determined by saved records

### Requirement: Replayable flat notes

The host SHALL receive omitted and retained messages. Bounded labelled attachments MUST follow notes, share a token ceiling and never feed the next summary. Canonical history MUST survive; original copies may use image placeholders and failure SHALL be reported without blocking notes.

#### Scenario: Resume
- **WHEN** a session resumes with old notes or a new mid-round checkpoint
- **THEN** project the saved selection and texts without another model call, regardless of the current writer, descriptor or policy limits
- **AND** verify known wire format and history on cold resume, fork or rebuild; reuse verification only for unchanged prefixes within one session
