## ADDED Requirements

### Requirement: Cache-only vendor model listing

The models.dev source SHALL list validated cached models for a requested
vendor, including IDs, display names, release dates, token limits, tool and
reasoning support, and input and output modalities when available. The source
SHALL apply the same validation and staleness policy used for lookups and use
the declared input limit when present.

#### Scenario: A cached vendor has mixed entries

- **GIVEN** a cached vendor has a model with an input cap smaller than its context window and an entry with an absurd context window
- **WHEN** the host lists models for that vendor
- **THEN** the valid model carries its input cap and the malformed entry is skipped
- **AND** listing completes without a network request

### Requirement: Model choices with sourced facts

Model selection SHALL use the discovered model set when discovery succeeds and
enrich it with cached catalog facts. It SHALL exclude models the catalog marks
as lacking tools or text output, retain models absent from the catalog, and
prefer catalog limits over provider-reported limits. When discovery is
unavailable, choices SHALL come from cached models that declare both tools
and text output. Choice facts SHALL carry provenance and choices SHALL sort
by newest release first, with unknown dates last and names breaking ties.

#### Scenario: Discovery contains a custom model and a non-chat model

- **GIVEN** the provider lists a known chat model, a custom model, and a model whose catalog entry produces only embeddings
- **WHEN** the host builds choices
- **THEN** the chat model carries catalog facts and the custom model remains available with any provider-reported facts
- **AND** the embedding model is excluded

#### Scenario: Discovery succeeds with no models

- **WHEN** a provider returns an empty model list
- **THEN** the resulting choice list is empty

### Requirement: Profile resolution for a selected vendor model

A host SHALL be able to resolve a selected vendor model through the existing
layered resolver, using catalog limits and reasoning support and accepting
explicit limits with their existing precedence.

#### Scenario: The host supplies custom limits

- **GIVEN** a catalog model declares reasoning support and the host supplies explicit limits
- **WHEN** the host resolves its profile
- **THEN** the profile uses the explicit limits and the catalog reasoning support with their respective provenance
