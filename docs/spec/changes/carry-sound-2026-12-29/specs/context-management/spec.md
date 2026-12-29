## ADDED Requirements

### Requirement: Bounded audio context

Audio MUST carry a URL or data URL, duration in seconds and optional transcript.
Planning SHALL estimate 10 tokens per second and keep a stable prefix of
placeholders before the newest clips. The window SHALL advance in steps of
four clips, subject to an 8 MiB decoded budget including estimates for remote
URLs. It MUST NOT fetch remote clips while planning.
Storage, journals, artifacts, compaction, summaries, transcripts and redaction
SHALL handle clips like images without changing checkpoint revisions.

#### Scenario: Omitted clip

- **WHEN** a clip falls outside the window or the model lacks Audio input
- **THEN** the plan contains stable text with duration and any transcript instead
- **AND** canonical history retains the clip and old journals remain readable
