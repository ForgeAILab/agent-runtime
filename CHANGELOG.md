# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project uses
pre-1.0 semantic versioning: while the major version is `0`, minor releases may
contain breaking changes and are coordinated with consumer proposals.

## [Unreleased]

## [0.20.0] - 2026-12-29

### Breaking

- Flat summaries no longer count turns. Replace `min_turns` and `retain_turns`
  with `retain_user_tokens` (20,000) and `retain_exchange_tokens` (`None` =
  the larger of 20,000 and 10% of input). Set smaller values for small models.
  The running input, steers and last complete exchange stay whole. The default
  summary usage ceiling is now 1,000,000 tokens to allow long source windows.
- Return `attachments: vec![]` or labelled `SummaryAttachment` texts in
  `SummaryModelResponse`. `SummaryModelRequest::messages` is prior notes plus
  newly omitted history; `omitted` and `kept` give the full canonical split.
  Attachments are renewed, not recursively summarized. Defaults: 8 texts,
  40,000 characters including labels, 15% of input for notes and texts together.
- `HistoryProjection` and `ProtectedSemanticSummary` expose `retained_users`
  below the absolute `omit_prefix` cut. `source_artifact` on the protected
  result is optional: canonical history remains authoritative, so a failed
  supplemental copy does not block a summary. Copies use image placeholders.
  Full-history forks inherit the projection, not the parent's artifact access.
- `Provenance::summary` carries the boundary, try number, writer and policy,
  coverage, before/after token estimates and original storage status on usage
  records and `RuntimeEvent::Usage`, even for zero-cost and failed flat attempts.

### Added

- Flat summaries run at 85% input pressure after a turn and before the next
  step, ahead of structural fallback. The latter waits for `SummaryModel::timeout`
  (default 60 seconds), supports interruption and checkpoints the result. A
  failed step attempt retries only after the planner counts another 5% of
  the input budget, with at most three failed attempts per turn. Recorded
  attempts survive restart. Explicit idle requests can still retry.
- Saved notes (including 0.19.0) survive writer, descriptor and policy changes.
  Current limits apply only to new output. The runtime checks the wire format
  and canonical source and reuses prefix verification only within the same
  append-only session. Neither checkpoint revision changes.
- `ContextCompacted` is emitted when a plan leaves out or replaces something new.
  It repeated with every request while a summary or an eviction stayed in place.
- `SessionHandle::try_semantic_compaction(purpose, trigger_tokens)` requests
  a protected summary between rounds at a lower absolute threshold, for example
  before handing off to a smaller model. The purpose is public accounting data.

## [0.19.0] - 2026-12-29

### Breaking

- Enable `agent-runtime`'s `lcm` feature for `agent_runtime::lcm`,
  `RuntimeBuilder::lcm`, soft turn boundaries, idle LCM compaction and expansion.
  `provider-summary` enables `lcm` too. Flat summaries need neither feature.
  To resume a saved LCM session, enable the feature **and** configure its
  coordinator. No session or journal conversion is needed.
- Use Rust 1.88 or newer for all workspace packages. Refresh your
  lockfile for `sha2` 0.11. Existing digests and IDs are unchanged.
- The `obs` feature, `agent-runtime-obs` and the reference
  `agent-runtime-cli` executable are removed. Drop those dependencies and the
  feature. Attach a host `EventObserver` or subscribe to session events, and
  run turns from your own executable (see `agent-runtime`'s `quickstart`
  example). The separate `agent-runtime-agent-cli` adapters remain available.
- `ImageWindow` literals now need `high` and `max_bytes`.
  Set `high` above twice `inline` to replace older images less often and
  preserve more of the cached prefix. Reaching either `high` images or
  `max_bytes` encoded URL bytes (including data URL headers) keeps the newest
  `inline` images. The newest user message remains exempt. `ImageWindow::new(n)`
  leaves both marks unset, preserving the old behavior and serialized form.
- `ContentPart::Audio { url, duration_seconds, transcript }`
  requires an arm in exhaustive matches. Old journals remain readable.
- Event schema 19 adds `ModelFallbackReason::CredentialRejected`
  (`credential_rejected`). After the existing renewal opportunity, a safe
  request can move to the next configured model, skipping the rejected
  provider/credential pair for this turn. Providers with multiple credentials
  under one name can distinguish them with `Provider::credential_binding`.
- `TurnCommitView` has `planned_input_tokens: Option<u64>`.
- `CompactionPolicy` struct literals need `user_bound_chars: 4_000`,
  `assistant_bound_chars: 1_000` and `tool_result_bound_chars: 200` for the
  new defaults. `CompactionPolicy::new` is unchanged and sets all three.

### Added

- Responses accepts user and tool audio on models with `Modality::Audio`.
  Planning estimates 10 tokens per second and keeps the newest clips in a
  stepped window capped at 8 MiB estimated decoded audio. Other adapters and
  older clips use a duration and optional transcript instead of the URL.
  MCP audio shares the image byte and count limits. When MCP supplies no
  duration, the client uses the WAV header or estimates from decoded size.

### Changed

- The planner leaves fitting requests intact, including tool results. On
  overflow, structural compaction reclaims reasoning, optional context and
  tool results toward the low watermark. It now shortens messages only if
  the request still exceeds the hard input budget, keeping both ends and
  shortening older assistant messages before user messages. Existing sessions
  can resume and compact again from canonical history.
- A semantic summary is due by the planner's count of the last request when that
  is higher than the provider's. Before, the planner could drop turns while the
  trigger still saw room.
- Command providers, CLI agents and stdio MCP now use `process-wrap` 10.
  Cleanup stops helpers even if the leader exits first and a helper keeps
  the output pipe open. This removes `command-group` and `nix` 0.27.

## [0.18.0] - 2026-12-29

### Added

- Set `DelegationConfig::deliver_during_turn` to `true` to append ready child
  outcomes after a provider tool step. `RuntimeEvent::ChildOutcomesDelivered`
  names the children on the serving turn. The message and its withdrawal from
  automatic delivery share a checkpoint. The default is `false`; keep the
  idle admission worker for outcomes that miss the last tool boundary.

- `RetryPolicy::offline_wait_ms` lets a turn wait out a lost connection after
  ordinary attempts run out. The window starts at the first connection failure
  and defaults to zero. Transports can mark DNS and connect failures with
  `ProviderError::with_endpoint_reached(false)`; older errors remain readable
  and do not trigger the wait. `ProviderAttemptFinished` keeps the real index
  and admitted delay but omits `max_attempts` from the first extra retry
  decision onward.

### Changed

- **Breaking:** Event schema 18 adds `ChildOutcomesDelivered { children }`.
  Update exhaustive matches; older journals remain readable. Full
  `DelegationConfig` literals need `deliver_during_turn: false` to retain
  idle-only delivery.
- **Breaking:** Full `RetryPolicy` and `ProviderError` struct literals need
  `offline_wait_ms: 0` and `endpoint_reached: None`, respectively, to keep the
  previous behavior.

## [0.17.0] - 2026-12-28

### Added

- `Provider::loads_abilities_in_place` lets exact-prefix adapters return tool
  schemas and skill instructions in discovery results. Chat Completions opts
  in. Exact or single-match searches load the match; broader searches list
  cards. Loaded tools run through `registry.call` until the prefix is rebuilt.
- Offline bundle inspection and reviewed skill imports in the optional
  `agent-runtime-plugins` library and `agent-plugins` command. See the
  [compatibility guide](docs/plugin-bundles.md).
- `Provider::replays_prior_reasoning` and
  `OpenAiConfig::without_prior_reasoning`.

### Changed

- **Breaking:** `registry.call` and its provider wire name `registry_call` are
  reserved. Rename host tools that would collide with either name.
- The OpenAI-compatible adapter returns a model's `reasoning_content` from
  earlier turns, not only from the active one. Dropping it rewrote history at
  every new turn, which lost the provider's cache and the model's reasoning.
  Reasoning from another provider or model, or of unknown origin, is still
  omitted.
- **Breaking:** `Message::for_reasoning_replay` takes an `UnsignedReasoning`
  instead of `earlier_turn: bool`, and `OpenAiConfig` has a `prior_reasoning`
  field.

## [0.16.2] - 2026-12-28

### Added

- `DelegationCoordinator::steer` sends input to a running child's current
  provider-backed turn under `delegation.steer` authorization. It returns a
  `SteerReceipt` without starting another task, or a `ChildSteerRejection`
  with the reason and original input.

### Fixed

- Compaction no longer evicts a note kept inside an older turn on its own.
  Doing so split the turn's conversation group, and the request failed with
  `invalid_pairing` on every later turn of the session.

## [0.16.1] - 2026-12-09

### Added

- `DiscoveredModel::context_tokens` and OpenAI-compatible `/models` gateway limit
  parsing (`context_window`, `context_length`, `max_model_len`,
  `max_context_tokens`, `max_context_window`, `max_input_tokens`,
  `max_prompt_tokens`, `max_output_tokens`, `max_completion_tokens`,
  `max_tokens`, nested `top_provider.*`, and `limits.{context,input,output}`),
  passed through into `ChoiceLimits`.
- `ModelsDevSource::find_model_by_id` for offline cross-provider lookup with
  first-party maker priority and exact, case-insensitive, final-segment, and
  separator-folded alias matching.

## [0.16.0] - 2026-12-08

### Added

- A trusted vendor table shared by provider presets, with lookup by ID or
  configured origin and presets for Z.AI and local OpenAI-compatible servers.
- Cache-only models.dev vendor listings with release dates, modalities,
  support for tools and reasoning, and separate input limits when declared.
- Origin-pinned model discovery for Chat Completions, Responses, Anthropic,
  and Gemini, with bounded pagination and typed authentication errors.
- Catalog-enriched model choices with field provenance and offline profile
  resolution that accepts explicit token limits.

## [0.15.0] - 2026-12-01

### Breaking

- `ProviderCacheContract` has a new public field, `trailing_system:
  TrailingSystemPlacement` (`Hoisted` by default, or `InPlace`). Struct
  literals without `..Default::default()` must set it. Records without the
  field load as `Hoisted`, and the field is omitted while hoisted.
- Anthropic requests change shape: system messages after the first
  conversation message leave the top-level `system` field. Sessions in flight
  take one cache miss on upgrade.

### Added

- `TrailingSystemPlacement` and `ProviderCacheContract::trailing_system`.
  Anthropic, Responses and Chat Completions declare `InPlace`; Gemini stays
  `Hoisted`. Builder reconciliation takes the field from the provider.
- Sent closing notes stay where they were sent. Under `InPlace`, the run
  planner records the system notes that close each request reaching the
  provider, when every one of them is `Public`, and renders them right before
  that request's response on every later request. An unchanged note is
  carried by its latest copy instead of being repeated; a changed one closes
  the next request. The record persists as redaction-safe extension state
  (`runtime.core.sent_notes`) and an unreadable record is discarded.
- `ContextPlanner::with_trailing_system`, `agent_runtime_context::closing_notes`,
  and `AnthropicConfig::with_mid_conversation_system` (overrides the model
  inference).

### Changed

- Anthropic renders system messages after the first conversation message
  where they stand: a `system` message after a user or tool-result message on
  models that accept one (Opus 5.x, Opus 4.8, Fable 5.x, Mythos 5.x,
  Sonnet 5.5, Haiku 5.5) when an assistant message or nothing follows,
  `<system-reminder>` blocks appended to that user message otherwise, and a
  user message of `<system-reminder>` blocks after an assistant message. Cache
  markers address canonical positions and never land on a `system` message.
- Under `InPlace`, the planner no longer counts a system message after the
  first conversation message as a leading system block, so a changing note no
  longer clears the provider boundary. A stable in-place note that no stable
  message follows fails closed.
- The goal harness splits its context: `<persistent_goal>` (Memory lane) keeps
  identity, objective, status, budget and tool policy and changes only with
  the goal; generation, usage and `updated_at` move to `<goal_progress>` after
  the conversation.

### Fixed

- An Anthropic goal continuation no longer ends with an assistant message,
  which current models reject as prefill.
- Models that think by default (Opus 5.x, Sonnet 5.x, Haiku 5.5, Fable 5.x,
  Mythos 5.x) send `thinking: {"type": "adaptive"}` with the block binding even
  without a reasoning control, so an account that enforces preserved thinking
  no longer returns 400 when a replayed prefix changes.

## [0.14.0] - 2026-11-30

### Breaking

- `PlanSegment` has a new public field, `wire_hash: Fingerprint`, and
  `SegmentFingerprint` has `wire_hash: Option<Fingerprint>`. Struct literals
  must set them. Saved plans and cache records without the field still load
  (`content_hash` stands in for it).
- `RuntimeEvent::CachePlanChanged` has a new field, `request_divergence`.
  Exhaustive patterns and struct literals must name it.

### Added

- `RuntimeEvent::CachePlanChanged::request_divergence:
  Option<RequestDivergence>`: where this provider request first differs from
  the previous provider request of the session, over every plan segment
  regardless of cache class. It carries a `RequestChangeKind` (`appended`,
  `changed`, `removed`, `inserted`, `moved`), the shared-prefix segment count
  and estimated tokens, the previous request's segment count, and the fragment
  kind and safe fragment ID on both sides of the break. After a resume the
  predecessor is the restored previous cache plan. It is diagnostic only: it
  does not enter fingerprints, cache identity, or checkpoint revisions, and the
  field is omitted when absent.
- `cache::request_divergence(previous, current)` and
  `ContextFragment::wire_hash()` in `agent-runtime-context`. The wire hash
  covers the content sent to the provider and excludes identity, placement,
  revision, cache class, conversation group, and pairing metadata.

## [0.13.0] - 2026-11-29

### Breaking

- `ContextFragment` has a new public field, `carried_by: Option<Carrier>`.
  Struct literals must set it; `ContextFragment::new` sets it to `None`. Its
  wire form skips the field when it is `None`, so checkpoints and journals are
  unchanged.

### Added

- `Carrier` (a fragment id and a content `Fingerprint`), the builder
  `ContextFragment::carried_by(fragment, content)`, and
  `FragmentContent::fingerprint`. While a plan sends a fragment's carrier with
  that content, `RunPlanner` omits the carried fragment and makes the carrier
  `Required` for that plan.
- `CompactionMemo` in `agent-runtime-context` (`record`, `replay`, `len`,
  `is_empty`).

### Changed

- `harness:todo-plan` is carried by the `write_todos` result for its revision,
  so a plan update no longer rewrites the request ahead of the conversation.
  When no such result is sent unchanged (bounded or evicted by compaction, or
  a revision from turn-end reconciliation), the plan is contributed as
  `Continuation` content in `ContextLane::TailContext`, after the conversation,
  instead of in the `Memory` lane ahead of it.
- `RunPlanner` calibrates its sizer from provider-reported input. After an
  attempt whose request matches its plan, recurring fragments are scaled by
  reported input over the raw estimate (5% margin, clamped), up to each
  fragment's earlier size. New fragments keep the raw estimate and correction
  budgets keep the raw sizer. Small or unreported counts leave the calibration
  unchanged.
- `RunPlanner` replays the last committed plan's compaction decisions before
  the budget check and compacts on top only when the replayed set is still over
  budget. Replayed decisions emit no `context_compacted` event. A replay that
  fails compaction validation falls back to a fresh compaction. Calibration and
  the memo are session-memory state: a resumed session starts with neither.

## [0.12.2] - 2026-11-29

### Added

- `ProviderCacheBoundary::ephemeral_message_count` and
  `with_ephemeral_message_count` so `ContextPlanner` can advertise an
  opportunistic rolling conversation breakpoint across contiguous
  `ContextLane::Conversation` messages ahead of `TailContext`/`NoCache`
  fragments during multi-step active tool loops without altering
  `CacheIdentity`.

### Changed

- `AnthropicProvider` now places a second rolling `ephemeral` `cache_control`
  breakpoint on the last markable wire message inside
  `ephemeral_message_count` whenever the normalized cache contract provides at
  least two breakpoints (`max_breakpoints >= 2`), and skips `thinking` /
  `redacted_thinking` blocks when attaching `cache_control`.
- `ActivationEpochs::advance` is now append-only, preserving the exact prior
  epoch prefix order and appending newly activated capabilities in canonical
  order so mid-session `registry.activate` calls do not reshuffle prior tool
  schemas and invalidate prompt caches. `ActivationEpochs::restore` remains
  compatible with legacy globally sorted persisted epochs.

## [0.12.1] - 2026-11-27

### Added

- Intra-turn compaction for long active tool loops: `RunPlanner::fragments`
  now marks older completed intra-turn tool exchanges (before the newest two
  completed exchanges) as `Optional` with per-exchange atomic
  `ConversationGroupId`s while keeping `UserInput`, mid-turn user steers, and
  the newest two exchanges `Required`.
- `Compactor::compact_with_sizer` defaulted method (used by `ContextPlanner`)
  and `StructuralCompactor` override so hard-budget compaction sizes framing
  and message overhead with the exact `RequestSizer`.

### Changed

- `StructuralCompactor` Stage 0 now strips stale unsigned reasoning on
  `Optional` intra-turn messages when another part remains, Stages 2–3 bound
  and elide paired `Optional` `ToolResult` / `History` text when all pairing
  peers are `Optional`, and hard-budget compaction adds a Stage 4 atomic
  oldest-group eviction fallback if Stages 0–3 still exceed `input_budget`.

## [0.12.0] - 2026-10-26

### Added

- `RuntimeBuilder::read_only_tool_names` lets a child factory name the tools
  it reviewed for a read-only child view. Both read-only filters (a read-only
  tool scope and the read-only workspace view) keep a named tool whose
  permissions go beyond filesystem reads, such as a network fetch or a
  host-defined artifact reader, as long as none of them is `fs.write`,
  `fs.create`, `fs.delete`, `host.fs.write`, `external.write`, or
  `process.spawn`. Unnamed tools keep the filesystem-read filter.
- `provider::citation`: a `CitationResolver` trait and, with
  `reqwest-transport`, `GroundingRedirectResolver`.
  `GeminiInteractionsProvider::with_citation_resolver` resolves grounding
  redirect citations to the pages they name before rendering: at most 64
  unique redirects per response, 8 in flight, 3 s in total, stopped by
  cancellation or the request deadline; an unresolved redirect is kept.
- `ReqwestTransport::redirect_location` reads a redirect's `Location` with one
  GET that neither follows it nor reads a body, under the transport's
  destination policy and origin pin.

### Changed

- Hosted-search citations link each source once per assistant message, not
  once per text block, in the Anthropic, Responses, and Gemini adapters.
- `artifact.read` returns a text artifact's page as text when an edge splits a
  UTF-8 character: the partial character is left out and `offset` and
  `next_offset` report the bytes returned, so following `next_offset` reads
  every character once. Text is decided by the artifact's media type
  (`text/*`, JSON, XML); other media and invalid UTF-8 stay byte arrays.

## [0.11.0] - 2026-10-25

### Breaking

- A delegated child task that stops at a limit is no longer reported as a
  completion carrying the child's last message (after an output limit, an
  earlier preamble). It is recorded as
  `ChildTaskOutcome::LimitReached { child, turn, limit, artifacts }`, emitted
  as `RuntimeEvent::ChildLimitReached`, and delivered as "stopped at its …
  limit"; the child stays idle with `last_error` naming the limit and accepts
  follow-ups. Event schema version 17. Exhaustive matches on either enum must
  handle the new variant. Recovery keeps an outcome an older build recorded
  for such a turn. Checkpoint constants are unchanged.
- `ToolRegistry` rejects two tools whose provider names collide (see Changed),
  so a registry that relied on hash suffixes to keep such names apart now
  fails to build.

### Added

- `SessionHandle::try_manual_semantic_compaction` runs flat semantic
  compaction for an explicit host request even when the current idle interval
  already had an attempt, so a host can retry a failed or fallback summary
  without a new turn. Every other idle admission rule still applies, and the
  interval stays attempted for `try_idle_semantic_compaction`.
- Ordered request-level model fallback. `RuntimeBuilder` accepts preflighted
  `ModelRoute` snapshots and an optional first-response timeout that spans
  open, empty streams, retries and backoff and disarms on meaningful progress.
  A safely failed request (unavailable route, first-response timeout, exhausted
  quota, exhausted transient retries, or a candidate that cannot represent the
  pending request) is replanned on the next
  route at the same tool step without replacing tools, authority, history or
  turn budgets; switches are reported as `RuntimeEvent::ModelFallback` after
  `RuntimeEvent::ModelProfileResolved`. Only fallback-enabled turns use the
  new transition table `MODEL_FALLBACK_TURN_TRANSITION_REVISION` (5);
  revision 4 and its fingerprints are unchanged, and checkpoints of either
  revision load. Compositions without routes keep their event sequences and
  retry behavior.

### Changed

- Provider tool names carry no hash suffix: every byte outside
  `[A-Za-z0-9_-]` becomes `_` and the name is cut to 64 bytes, so
  `registry.activate` is sent as `registry_activate`. Models may answer with
  either form. `ToolRegistry` rejects two tools that map to one provider name
  (or an empty one) as a conflict, adapters reject such a request, and
  `agent_runtime_core::tool::provider_tool_name` exposes the mapping. The
  retriever revision is now `capability-retrieval.deterministic.v3`.
- Working-proof restarts use the profile label `rt.gc.restart.proof`; bench
  aggregation preserves the historical label separately for older captures.
- GC report documentation clarifies that a retry-exhausted session is skipped
  for the current pass, omitted from continuation and error lists, and retried
  on the next pass with dirty state retained.

### Fixed

- `registry.search` no longer hides matches. A query's words now match the
  parts of a capability's name (`web search` finds `web_search`), results
  without a domain filter alternate between domains instead of letting a large
  skill set fill them, a domain filter that matches nothing answers from every
  domain with a note, and matches that were found but not staged are listed
  under `not_staged` with the reason.
- A call to a tool the request did not offer is answered with the list of
  tools it did offer.
- Prompt pre-activation no longer binds a skill on one shared word; it needs
  the skill's name, a host hint, or two matching terms.
- Collection keeps its first 32 reused proofs and cold-traces only excess
  roots; uncertified pins and memo misses no longer discard admitted proofs.
  Excess roots skip proof admission and memo lookup counters while stale
  non-head-root memo entries are still removed. Current-head identity is
  validated on load even if an epoch change prevents its first proof reuse.
- Repeated live or dead inventory ids restart collection under the existing
  retry bound before any release batch can contain duplicate ids.
- Inventory duplicate tracking reuses cold live entries and proof bitmaps
  before tracking member-layer hits, preserving cursor capacity with held
  leases; remaining tracking is charged and freed when inventory finishes.
  Layer/count guards also check shared seen state and return contract errors.
- Collector-driven memo evictions emit `rt.memo.eviction` without changing
  LRU priority. Memo protection snapshots leased sessions once per collect call.

## [0.10.0] - 2026-10-24

### Breaking

- Bounded collection calls (journal hot path P4). `JournalGcRequest` gains
  `work_budget: JournalGcBudget` (serde default; use `JournalGcRequest::new`
  / `with_budget`); `JournalGcReport` gains `progress: Option<JournalGcProgress>`,
  `has_more` and `work_units` (serde defaults: historical reports decode as no
  continuation and unknown progress). A successful `collect` may now yield
  before visiting every dirty session: hosts loop while `has_more`, refreshing
  `expected_root_epoch` before each call, and may sum reports with
  `JournalGcReport::accumulate`. Counts, receipts and unreadable sessions are
  per call. A stale `expected_root_epoch` still conflicts; `max_objects` still
  bounds membership releases per call. Reports also carry
  `zero_work_calls` and `over_capacity_sessions` (a session over the 16 MiB
  cursor cap is skipped and reported instead of failing the call).
- `JournalStorage::apply_collection` returns `JournalCollectionReceipt`
  (`receipt` plus `rewritten_units`); a preflight `Fits { units }` above the
  plan's `max_units` is rejected by the engine.
- `JournalStorage` requires `collection_capability`, `collection_page`,
  `prepare_collection_apply` and `apply_collection` with no default bodies.
  New DTOs:
  `JournalCollectionLimits`, `JournalCollectionPageKind`,
  `JournalCollectionContinuation` (opaque, scope- and fence-bound),
  `JournalCollectionPageRequest`, `JournalCollectionPage`,
  `JournalCollectionItems`, `JournalCollectionPlan`,
  `JournalCollectionPreflight`. `members`/`pins` remain for non-collection use;
  collection no longer calls them. No journal object or checkpoint schema
  changes; the packed reference adapter needs no metadata migration.
- Storage conformance adds `bounded_collection_protocol` (fence-bound one-item
  pages, stale-fence and cross-scope continuation rejection, no-effect
  preflight, complete atomic apply, stale-plan rejection) with broken-adapter
  controls for unbounded pages, stale pages, partial applies, under-reported
  preflight units and dropped pin pages. Collection
  conformance fixtures drain explicitly.

- `runtime::SessionState` fields are private. Read them through `history()`,
  `usage()` and `manifests()`; construct with `SessionState::with_history` or
  `Default`. Runtime-owned mutation now records every changed suffix, so the
  live journal snapshot view cannot reuse a stale prefix, and the public
  `run_turn` no longer turns that view off.
- The hidden internal `checkpoint::JournalCheckpoint` drops
  `from_checkpoint_view`; its snapshot is read through `snapshot()` and
  replaced only through the validating `with_snapshot`.

### Added

- `ArtifactProvenance::child` optionally names the delegated child behind a
  parent-owned artifact; stored child replies set it. Records without it load
  unchanged, and it is omitted when absent.
- Read-only child history snapshots and subscriptions expose committed messages,
  pending presentation, retained backend observations, and a live-event watermark
  without running a dormant child or acknowledging its result.

### Changed

- Collection reuses authenticated closure proofs for current heads and certified
  historical pins, avoiding repeated reads of unchanged closures.
- Reused proofs are capped at 32 roots per session mark. Exceeding that cap
  discards the reused proofs and falls back to complete cold tracing.

### Fixed

- GC reports incomplete membership inventories in
  `JournalGcReport.unreadable_sessions`, preserving durable state and dirty
  hints for repair.
- Collection bounds retries per session mark across calls: one restart is
  allowed, and a second invalidation skips the session for the current pass
  while retaining its dirty state.
- Idle memo heads are evictable when the memo needs space.
- Malformed or truncated tool arguments can receive bounded correction attempts
  with input-budget, cancellation, deadline, and provider-cache checks. Invalid
  calls and sibling calls from the discarded response are never dispatched.
- Child transcripts retain native backend tool and hosted-search observations
  in canonical message order across protected resume and failed-save rollback.
- The lockfile uses `tokio` 1.53.3, whose `AsyncFd` constructors no longer
  violate I/O safety (RUSTSEC-2026-0386).
- The lockfile uses patched TLS certificate validation and trust-root packages:
  `rustls-webpki` 0.103.16, `webpki-root-certs` 1.0.10, and `webpki-roots` 1.0.10
  (RUSTSEC-2026-0381, RUSTSEC-2026-0382, and RUSTSEC-2026-0383).

### Upgrade notes

- Storage adapters and forwarding wrappers must implement or explicitly forward
  all four new collection methods. Declare bounded support with
  `JournalCollectionLimits`, provide fence-bound pages without materializing
  the whole session, implement a read-only, no-effect preflight, and apply the
  complete plan atomically within its unit bound. Return exact physical
  receipts and `rewritten_units` in `JournalCollectionReceipt`. Adapters that
  cannot meet this protocol must declare
  `JournalCollectionCapability::Unsupported`; collection is refused and all
  content is retained.

### Known limitations

Owner-accepted on 2026-10-23:

- On the B/4000 benchmark, open/commit gate hold is ~1.4 s plain / ~1.7 s tool
  against a target of <1 s. The writer-open view (P3) is planned for later.
- B/100 tool overhead is ~60 ms against a ~50 ms target.

## [0.9.0] - 2026-10-20

### Breaking

- `JournalGcReport` gains `unreadable_sessions: Vec<SessionId>`; struct literals
  must set it (older serialized reports deserialize with an empty list).
  Collection silently skips per-session state/fence conflicts and reports only
  other non-retryable read/apply failures as sorted unique unreadable session
  ids. Skipped sessions preserve durable state and dirty hints for retry on the
  next call. Retryable and domain-wide failures, including poisoned engine
  locks, still abort; previously acknowledged session transactions remain applied. Storage
  adapters must mark ambiguous/lost apply acknowledgements retryable;
  non-retryable apply errors must leave the transaction unapplied. Storage
  conformance (`atomic_apply_cuts`) now rejects a non-retryable error from the
  after-commit cut.

### Added

- Storage conformance cases for unreadable-session collection, membership checks
  on warm body-cache hits, exact object lookup across four-byte id-prefix
  collisions, and membership enumeration after release or without admission.
  Collection regressions cover silent conflict skips and poisoned engine locks.
  Packed reference storage treats SQLite BUSY/LOCKED as retryable; I/O errors
  are retryable at ambiguous COMMIT boundaries, while proven no-effect failures
  remain non-retryable. Real writer-contention tests verify apply and collection.

- `SessionHandle::take_unresolved_injections` (with `UnresolvedInjections`):
  when a turn's acceptance checkpoint fails with an outcome the protected
  store cannot prove, the fenced session hands the injected content it
  drained for that turn back to the host, once, with the turn id as
  information only. The outcome stays unknown: re-injecting the items into
  the reopened session delivers them twice if the acceptance landed, and
  dropping them loses them if it did not. The runtime makes no exactly-once
  promise across an unresolved acceptance, as with content still queued when
  a process crashes; the injection queue remains process-local.

### Changed

- A turn's input and drained injections are staged outside live history while its
  acceptance checkpoint is pending, so an ordinary save racing that checkpoint
  (`persist`, `shutdown`, background saves) publishes only the last committed
  boundary and never waits on it. `SessionHandle::history()` therefore excludes a
  turn's input and injected content while acceptance is pending and normally
  shows them once its acceptance checkpoint commits, not at turn start. If
  the store cannot prove the outcome after an error, the staged messages enter
  the fenced session's live history; their visibility does not prove acceptance.

### Fixed

- CLI agent turn cleanup signals the spawned CLI's private process group
  directly on Unix, avoiding external `kill` argument parsing. Reaped child
  ids, special signal targets, and the host's process group are excluded.

- A turn whose protected acceptance checkpoint is proven not to have committed
  (for example after a transient storage error) no longer leaves its input and
  the injected content drained for it in the live session. A later `persist()` or `shutdown()`
  published that history to the ordinary store past the protected terminal
  checkpoint, and every later resume failed with "canonical session history
  and terminal checkpoint are from different boundaries". The live session
  now stays at its last committed boundary and the drained injected content
  goes back to the front of the queue. The requeue happens only when the
  protected store proves the checkpoint absent: an error alone does not (a
  commit can land and lose its acknowledgement). A native writer proves it
  through its renewed, unchanged head; a legacy store is read back, and a
  read-back holding the checkpoint resolves the save as accepted. When the
  outcome stays unknown, the staged input and injections enter live history
  and the session's persistence is fenced: every later save from that live
  session fails with a conflict, and a reopen recovers whichever boundary the
  protected store holds.

## [0.8.0] - 2026-10-20

### Breaking

- After collection, journal replays older than 64 revisions can return
  `StateConflict` instead of the original result. Collection preserves the
  inclusive `current_revision - 64` boundary and the current writer epoch's
  last operation. A pruned operation never applies again.
- `ChildTaskResult` gains `reply: Option<Box<ArtifactRef>>`
  and `DelegationConfig` gains `delivery_inline_bytes`. Struct literals must
  set them; `ChildTaskResult::reply` deserializes as `None` from older state.

### Added

- A storage-generic session-journal engine. Every session write, including
  control writes, checks a revision/writer-epoch/control-generation fence to
  prevent stale writes from losing pins, retirement grants or dependency
  candidates. `JournalEngine<S>` runs commit,
  projection, validation, lease, retirement and collection semantics over any
  `JournalStorage`, which supplies atomic transactions, fences and object
  membership. `JournalEngineConfig` controls collection and the bounded memo.
  `InMemorySessionJournal` now wraps this engine over `VolatileJournalStorage`
  with its existing API. Storage receives each write's new objects as one
  batch so a host can compress and seal them together.
- A bounded validated-root memo lets new writers reuse heads already validated
  in the same engine, avoiding repeated closure reads across writer epochs.
  `JournalReader::extension` reads one opaque extension in O(log n) objects;
  structured runtime cache state remains subject to the reader's JSON limits.
- `JournalApplyReceipt` reports the body count and encoded bytes physically
  deleted by `JournalStorage::apply`, within the declared
  `JournalBodySharing::{Global, PerSession}` scope. The additive
  `JournalStorage::sharing()` defaults to `Global` to preserve existing
  adapters; `VolatileJournalStorage::new(sharing)` selects either mode.
  Per-session copies need no cross-session body index. Sealed packs
  may defer deletion below a 25% dead-byte threshold while reads stop
  immediately; receipts count bytes when a rewrite physically removes them.
  Collection now sweeps dirty sessions incrementally.
  Deferred adapters can supply `JournalStorage::retained_bytes(domain)` so
  `JournalEngine::retained_bytes` includes unserved bytes until physical removal;
  its default keeps the existing live-membership diagnostic.
- Testkit `conformance::journal_storage::assert_journal_storage_conformance`
  checks storage transactions, restart recovery and the protected, ordinary and
  collection engine suites. `JournalCollectionHost` is implemented for
  `JournalEngine<S>`; broken storages verify named failure cases, including
  premature shared deletion and serving released bodies in both sharing modes.
- Optional Anthropic thinking block-binding controls through
  `AnthropicConfig::with_thinking_block_binding`, with `error` or `drop_block`
  prefix-mismatch behavior for explicit adaptive or budget thinking. The
  required beta is added only when the control is attached; beta header values
  are merged without duplicates in first-seen order. The default is unset.
- Explicit host-triggered retirement and logical collection in the volatile
  `InMemorySessionJournal`, with revision-bound retention authorization, durable
  migration/fork/child and historical pins, transactional root/pin epochs,
  bounded deletion, protected orphan-staging reclamation and retirement
  tombstones. Collection preserves live canonical history, LCM summary sources,
  retained checkpoint closures and execution replay fences. Default constructors
  still return typed unsupported until the host enables collection; no schedule,
  TTL or automatic lease expiry is introduced. Existing object/head/checkpoint
  formats and required `SessionJournal` methods are unchanged.
- Named third-party protected/ordinary collection conformance suites, 24 explicit
  operation/GC-step interleavings, real runtime fork/Continue/pending-child
  schedules, retained-byte evidence, and broken adapters that lose pinned
  objects, ignore epochs or clear a pending intent on failed repair. Backend
  storage compaction is tested separately from logical GC and LCM compaction.
  The suite requires every journal object kind to survive collection, transfer
  pins and renewed leases to protect superseded roots, retirement grants to be
  session-scoped, ordinary FromIndex suffixes to outlive their parent, and an
  open of a partly collected root to fail before returning a lease.

### Changed

- Opening a session whose ordinary and protected journals both have native
  heads skips legacy v3 loads. Absent native heads and supported partial-import
  repair still load the legacy records when needed.
- Native adoption is opt-in through `journal()` on every configured store.
  Existing store implementations, methods and v0.6.x/v0.7.0 materialized
  formats remain unchanged: `SessionSnapshot` is unversioned and
  `TurnCheckpoint` stays schema 3 / transition revision 4. Schema 4 identifies
  journal objects, heads and referenced checkpoints only. Valid v3 checkpoints
  and v3-era snapshots, including unfinished turns, remain readable throughout
  the entire first native-writer release; removing readers needs a separate
  coordinated change.
- A capable ordinary/protected pair imports v3 once under writer fences,
  publishing the exact protected head before its independently projected
  ordinary head. Import freezes requests, signatures, prepared actions and
  committed outcomes without provider/tool I/O. A crash before exact publication
  leaves v3 authoritative; after it, native discovery repairs only the supported
  partial import. Original v3 records remain unchanged. Mixed pairs stay legacy
  before any native head; detectable native data with a lost capability fails
  closed. Ephemeral starts bypass all durable discovery and operations.
- **Downgrade:** stop all old legacy writers before native adoption; they hold
  no journal fence. An old binary must never execute a migrated session from
  the stale v3 records it can still see. Downgrade requires an explicit idle
  export with verified semantics, or restoring a host backup with writers
  stopped. A separately materialized schema-3 checkpoint remains schema 3;
  readable JSON does not establish old-binary execution compatibility.
- Retention is explicit host policy: no automatic GC, TTL or lease expiry.
  Collection keeps live canonical history, LCM summary sources, retained roots,
  staged work and migration/fork/child pins. Logical supersession alone permits
  no deletion. Unsupported collection retains content; physical backend
  compaction and LCM context compaction do not delete canonical history.
  Published corruption fails closed and needs verified host repair; only an
  unpublished torn tail may be quarantined under the writer fence. The neutral
  reference is volatile; production adapters must supply their own durable
  framing, fsync/transaction and cross-process fences.
- **Pre-1.0 coordination:** native persisted-store adoption is a coordinated
  compatibility boundary. A failing Smith, Nyx or Open Forge gate blocks a
  compatible release. Record product and runtime commits, run product store
  checks, and adopt one shared immutable landed tag or exact revision across
  runtime packages; local overrides and moving `main` pins do not qualify.
  The read-only Nyx reference currently tracks `main`, so its release adoption
  remains blocked.
- Measured native-journal byte totals after the representation refinement are
  below. Each cell is **serialized submission bytes / newly retained immutable-object bytes**,
  not physical disk, encryption, compression, WAL or index amplification. A turn
  is the second turn after bootstrap under an identity ordinary projection.

  | Path | N=100 | N=1000 | N=4000 |
  | --- | ---: | ---: | ---: |
  | Plain bootstrap | 146,814 / 239,857 | 1,062,815 / 1,742,270 | 4,133,607 / 6,767,016 |
  | Plain protected turn | 42,041 / 48,051 | 43,740 / 49,764 | 43,088 / 49,112 |
  | Plain ordinary terminal | 10,867 / 28,134 | 11,815 / 29,671 | 12,263 / 29,681 |
  | Tool bootstrap | 154,239 / 247,610 | 1,070,240 / 1,750,023 | 4,141,032 / 6,774,769 |
  | Tool protected turn | 108,028 / 119,907 | 111,468 / 123,375 | 110,164 / 122,071 |
  | Tool ordinary terminal | 16,496 / 34,042 | 17,848 / 35,983 | 18,520 / 36,217 |
  | Plain unchanged boundary | 1,183 / 2,015 | 1,187 / 2,021 | 1,187 / 2,021 |
  | Tool unchanged boundary | 1,180 / 2,011 | 1,184 / 2,017 | 1,184 / 2,017 |

  Unchanged boundaries submit zero drafts and zero body bytes; their nonzero
  totals are revisioned metadata. At N=4000, plain bootstrap fell from
  9,114,257 / 20,124,203 bytes to 4,133,607 / 6,767,016; the latter retained
  size is 3.82× one 1,772,321-byte legacy snapshot. Legacy complete-turn
  protected / ordinary-terminal bytes remain 5,659,421 / 1,772,321 (plain) and
  11,326,721 / 2,277,973 (tool). Opaque host extensions still cost whole-value
  replacement bytes. Bootstrap, legacy writes, full materialization and policy
  validation remain history-dependent; the roughly-flat end-to-end CPU target
  was **not met**. N=10,000 cannot exercise a successful turn because the existing
  4,096-entry stable-history identity limit rejects planning before provider I/O.

  The separate N=1000 retention measurement keeps 570,121 encoded immutable bytes
  before collection, 404,529 with the canonical session still live (165,592
  reclaimed), and 0 after authorized retirement and pin release. It excludes the
  small replay/tombstone indexes and physical amplification. Detailed measurement
  and follow-up evidence, including per-commit rows and reproduction commands,
  is in [development.md](docs/development.md).

### Fixed

- LCM condensation now carries the newest full covered-entry size tier
  instead of triggering on active-node count. Without token pressure, depth
  stays logarithmic while the frontier can retain about `fanout - 1` summaries
  per tier, using more context than a frontier capped at fanout. Existing
  soft/hard pressure thresholds still bound context: after leaf compaction
  cannot relieve pressure, condensation can merge a smaller tier or the
  smallest adjacent pair. Pending operations reproduce the admitted pressure
  mode on resume without a new persisted field; older algorithm responses
  retain source-identity validation. Existing nodes and explicit-child-set
  condensation planning retain their contracts.
- Retired native sessions now reject read-only latest-root opens as an explicit
  conflict, including after collection. Runtime views check the journal before
  loading legacy records, so imported sessions cannot fall back to their stale
  v3 snapshots during fork, session-exists, child recovery/rebind or watermark
  refresh. Writer refusal and pinned historical reads are preserved. Collection
  conformance distinguishes retirement from absence, and runtime GC schedules
  assert every expected success or stale-mark conflict.
- Waiting for a user, internal, or resumed turn to complete now also waits for
  its execution gate and active-turn admission to be released. Previously a
  host waking from `TurnHandle::completed` or `SessionHandle::run` could have
  an immediate local tool action refused as non-idle, or an explicit idle
  compaction return `Busy`, even though that turn had completed.
- Automatic child-completion delivery is no longer refused when its batch
  passes the 4,096-character internal-turn limit. Such a batch stayed ready,
  so one long child reply blocked every later delivery to that parent.
  Replies are now inlined while they fit `DelegationConfig::delivery_inline_bytes`
  (default 4,096); a longer reply is delivered as its opening 1,024 bytes plus
  a reference to a parent-owned copy (purpose `delegation.child-reply`), and
  a `delegation.child-completion` turn is bounded by
  `MAX_CHILD_COMPLETION_TURN_CHARS` instead of the general limit.
- A delivered child outcome now lists the artifacts transferred to the parent
  (parent id, child source id, media type, size); before, the model was never
  told they existed.

## [0.7.0] - 2026-10-18

### Changed

- A provider error now carries the reason the provider gave, such as Gemini's
  `invalid_request: Request contains an invalid argument.`, instead of only
  "provider rejected the request". Every adapter checks the reason against the
  credentials it sent on that request and drops the whole reason if it repeats
  any of them; a kept reason is bounded to 300 characters and kept as
  `provider.detail`, with the HTTP status as `http.status`. The reqwest
  transport reads it too, including from Gemini's SSE-framed error bodies.
  Authentication rejections carry the reason as well, so a gateway's 403
  "Insufficient quota" no longer reads as a rejected key.
  `agent-runtime-provider` now depends on `url` unconditionally.
- A provider `BadRequest` converts to `ErrorKind::Provider` rather than
  `ErrorKind::Config`, so a rejected request no longer displays as
  `Config: ...`. `Unsupported` stays `Config`; failure classes are unchanged.
- `CharRatioSizer` counts a reasoning part's signature at its own ratio,
  `signature_chars_per_token` (default 6, settable with
  `with_signature_chars_per_token`). Gemini bills its replayed search steps,
  which live in those signatures: one search call and result cost about
  9,000 input tokens that the planner used to count as zero. The new public
  field breaks struct-literal construction, and the sizer revision is now
  `char-ratio-2`.

### Fixed

- A native session no longer wedges after its terminal publication fails. When
  a later input was saved to the ordinary store after that failure, resuming
  republished the terminal boundary with a shorter history than the stored
  projection; the native writer refused it as a non-append, failed the turn and
  left the session at a non-terminal checkpoint on every resume, while the
  legacy path overwrote the projection and continued. The writer now submits
  such a history as one complete replacement (`JournalTransitionDelta::bootstrap`
  over an existing head), which `InMemorySessionJournal` accepts and projects
  like a bootstrap. `assert_ordinary_session_journal_conformance` now requires
  ordinary journal adapters to accept the same replacement; one that still
  rejects it fails closed as before.
- Restoring a parent no longer fails when the host cannot compute one child's
  policy fingerprint, for example after that child's profile changed. That
  child is marked incompatible (non-resumable if it was interrupted) and the
  parent and its other children restore.

## [0.6.2] - 2026-10-18

### Fixed

- Gemini Interactions no longer rejects history that holds an unsigned
  function-call step it still checks: tool calls continued from another
  provider, or a turn saved before it answered. Such steps now lead with
  Google's `skip_thought_signature_validator` placeholder thought. Steps in
  earlier turns that ended with an answer are sent unchanged.

## [0.6.1] - 2026-10-18

### Fixed

- Starting a session or a child session no longer overflows a 2 MiB stack in
  debug builds. The startup body introduced with the session journal (~30 KB as
  a future) is boxed, so hosts that spawn children from inside a tool call stay
  within default test and worker thread stacks.

## [0.6.0] - 2026-10-18

### Changed

- Existing schema-3 sessions now move once to native journaling when both the
  ordinary and protected stores expose `SessionJournal`. Import is fenced and
  idempotent, publishes the exact checkpoint head before the separately
  projected ordinary head, repairs an interrupted ordinary publication on the
  next open (only while the exact head is still the imported v3 checkpoint;
  otherwise the open is an incompatible-store error), and never rewrites or
  prunes the v3 records. Mixed-capability
  pairs remain wholly materialized until a native head exists; after that, a
  detectable lost capability is an incompatible-store error rather than a
  fallback to stale v3 state. Mid-turn requests, prepared interactions,
  committed model/tool/cache results, deadlines, watermarks and pending LCM
  summaries retain their exact protected representation, without provider,
  model or tool calls during import. Because the v3 records stay in place, a
  release older than this one must not resume a migrated session: it would
  read the stale v3 pair. Upgrades must also stop older writers of a session
  before a new runtime resumes it; legacy-mode writers hold no journal fence.

- **Breaking:** the schema-4 journal vocabulary released in 0.5.0 grows so a
  native turn costs O(delta). `JournalObjectKind` gains `ExtensionReference`,
  `ManifestReference`, `JsonValue`, `JsonInline`, `JsonBranch` and
  `JsonObjectEntry`, `JournalSequenceNode` gains `JsonLeaf`,
  `JsonValueBranch` and `JsonBranch` (valid only below a persistent JSON
  array; generic sequences reject them), and
  `JournalTransitionDelta` gains `extension_references` and
  `manifest_references`, so exhaustive matches and struct literals must add
  them. The native writer now sends the Runtime-owned
  `runtime.core.previous_cache` record and new manifests only by reference to
  persistent JSON drafts: an ordinary `SessionJournal` adapter must resolve
  them from the commit's drafts or its own pinned closure and store that form
  under the same object IDs (`assert_ordinary_session_journal_conformance`
  now checks this; `assert_session_journal_conformance` checks that protected
  adapters admit and keep shared structured prefixes), and a
  `JournalProjectionPolicy` that changes or omits those records on a commit
  that references them rejects the commit. Persistent JSON now uses
  minimum-height arrays, typed compact values with a 1,024-byte threshold and
  cached path/root encodings; this directly replaces the unreleased native
  writer shape and adds no compatibility reader for it.

### Added

- `RUNTIME_PREVIOUS_CACHE_NAMESPACE`, `JOURNAL_INLINE_JSON_MAX_BYTES`,
  `journal_json_can_inline`, `JournalCompactObjectId`, `JournalJsonValue`,
  `JournalJsonArray`, `JournalJsonBranch`, `JournalJsonInline`, `JournalJsonItem`,
  `JournalJsonObjectEntry`, `ReferencedSessionState`, `ReferencedTurnManifest`,
  `InMemorySessionJournal::object_bytes` and `journal_json_identical` (exact
  JSON identity that distinguishes `0.0` from `-0.0`, for encoding caches).

### Fixed

- Gemini Interactions keeps Google Search call and result steps, which can carry
  a response's only signatures, and replays them in the order Gemini streamed
  them. A response that searched and called tools now continues instead of
  failing with "signed continuation is incomplete or out of order".
- Command providers now report stderr overflow deterministically even when stdout and the child process finish first.
- Resuming an unfinished turn no longer needs close to 2 MiB of stack in debug
  builds. `ModelResponseReady` recovery plus its continuation used ~1.8 MiB on
  the materialized path and ~2 MiB on the native path (so for every imported
  session), within 64 KiB of a default Tokio worker; it now needs ~1.25 MiB.
  Release builds were unaffected.
- The read-only session/checkpoint views used by fork, child recovery and
  child rebind now report an incompatible store when their store lost its
  journal capability but the paired store has a native head, instead of
  returning that store's stale materialized (for example pre-import v3)
  record.

## [0.5.0] - 2026-10-16

### Added

- `agent::one_shot` calls on a provider or external agent, with bounded text,
  typed finishes and errors, caller-owned usage, deadlines, and cancellation
  of child work when the call's future is dropped.
- Per-turn `ExternalTurnRequest::instructions`, appended after configured
  backend instructions. Claude Code uses `--append-system-prompt`; Codex
  prefixes instructions to its input. Both CLI configs now accept optional
  standing `instructions`.
- Opt-in `agent-runtime-provider/reqwest-transport`: a shared streaming
  `ReqwestTransport` with a required, non-exhaustive destination policy
  (`DestinationPolicy::{PublicHttps, Loopback, ConfiguredOrigin}`), optional
  exact-origin pinning (required for `ConfiguredOrigin`), a configurable
  connect timeout, checked and pinned DNS answers, no proxies or redirects,
  bounded error bodies and response headers, and redaction-safe diagnostics.
  The CLI now builds on the shared `PublicHttps` mechanism with its existing
  exact-origin policy.

### Changed

- **Breaking:** `ExternalTurnRequest` is non-exhaustive. Consumers should use
  `ExternalTurnRequest::new(input, turn, cancel)` and assign optional fields
  instead of constructing it with a struct literal.

## [0.4.0] - 2026-10-15

### Added

- The flat semantic summary is back as an opt-in alternative to LCM, for
  hosts that do not use lossless context memory.
  `RuntimeBuilder::semantic_summary(Arc<SemanticSummaryCoordinator>)`
  installs it, and the `agent_runtime::harness` names it had before LCM
  (`SemanticSummaryCoordinator`, `SemanticSummaryPolicy`, `SummaryModel`,
  `ProtectedSemanticSummary`, `protected_semantic_summary_from_state`, the
  `SEMANTIC_SUMMARY_*` constants) are public again.
  - A runtime has at most one strategy: `build` rejects the flat summary
    together with LCM, including a generic registration under the
    `harness.semantic_summary` component id, and together with
    `soft_on_turn_boundary(true)`.
  - `SessionHandle::try_idle_semantic_compaction` runs idle compaction and
    returns the protected summary as `SemanticIdleCompactionAdmission`.
    LCM's `try_idle_compaction` is unchanged.
  - `SessionHandle::restore_semantic_summary_if_absent` restores state a
    host keeps outside its ordinary session store, fail-closed.
  - With the flat summary configured, persisted `harness.semantic_summary`
    state resumes as live state and is never imported into LCM. With LCM,
    or with neither, resume behaves as before.
  - The state keeps the schema-v1 wire format, which the LCM importer reads,
    so a session can still move to LCM later.

### Changed

- **Breaking:** `HarnessEvent` gains `SemanticSummaryFallback`, reported as
  `RuntimeEvent::Downgrade { capability: "semantic_summary" }`. The event
  schema is unchanged. `CHECKPOINT_SCHEMA_VERSION` stays 3.

## [0.3.0] - 2026-10-15

### Added

- Hosted web search. A `ProviderRequest` can declare the provider's own web
  search, with an optional per-response cap, and a capability flag tells a
  host beforehand whether an adapter supports it. Responses (including xAI)
  maps it to `web_search`, Anthropic to `web_search_20250305` and Gemini to
  `google_search`; Chat Completions reports it unsupported.
  `RuntimeBuilder::hosted_tools` declares it on main-agent requests.
  - `RuntimeEvent::HostedSearch` carries the query, the sources found and,
    for a page step, the action (open page or find in page) with its URL
    and pattern.
  - Citations are rendered into assistant text as Markdown links, without
    repeating a link the cited text already contains. Usage records the
    search count.
  - Provider-opaque blocks never enter canonical history, so a session can
    continue on another provider.
  - An Anthropic organization without web search gets a classified error a
    host can fall back on.

- Image content in tool results and requests.
  - MCP `image` blocks become `ContentPart::Image`, bounded by host-set
    `max_image_bytes` and `max_images` and limited to png, jpeg, gif and
    webp. An image over a bound becomes a text line naming its type, size
    and the reason.
  - Chat Completions sends each run of tool-result images in one following
    `user` message, labelled with its `tool_call_id`. Text-only results
    serialize byte for byte as before.
  - The context planner projects images before sizing and cache identity.
    A text-only profile gets no image parts. `ContextPolicy`'s optional
    `ImageWindow { inline: K }` keeps the newest images inline and replaces
    older ones with a placeholder. `ContextPlanned` reports how many images
    were replaced and why.

- Pinned abilities and capability browse. `RuntimeBuilder::pinned_abilities`
  places named abilities in every authorized session's first activation
  epoch, independent of retrieval. `registry.search` without a query lists
  the authorized catalog with per-domain counts, and explicit searches also
  score a card's title and summary. A protected `registry.activate` tool
  stages named ids through the same transaction as search. Scope inputs
  accept allow and deny patterns (`CapabilityPattern`), and sessions expose a
  read-only capability catalog to hosts.

- SessionJournal contracts and readers (U9 merge group A), in
  `agent_runtime_core::journal`. This is the contract a host store implements
  to persist a session as immutable content-addressed objects plus a head, so
  that a transition writes only what changed. It contains the `SessionJournal`
  trait and its request, lease, head, batch and commit types; the frozen
  `journal-json-1` encoding with domain, type and version separated SHA-256
  object IDs; `JournalReader`, which materializes a `SessionSnapshot` or
  `TurnCheckpoint` from a journal head under host-supplied limits; and
  `SnapshotJournal`, an adapter over an existing `SessionStore` and
  `CheckpointStore` pair that keeps writing full snapshots.
- The runtime does not write a journal yet. Nothing here activates a native
  writer, an import or a collector; those are later merge groups.
- The journal changes no persisted data. `CHECKPOINT_SCHEMA_VERSION` stays 3,
  session snapshots stay unversioned, and the journal adds nothing to the
  checkpoints and snapshots a host's stores write. A host can upgrade without
  changing a store or a schema guard. (External tool dispatch, below, adds
  additive checkpoint state of its own.)
  `JOURNAL_SCHEMA_VERSION` (4) tags journal heads, objects and reference
  checkpoints only. A host that publishes those through its own
  `SessionJournal` cannot read them with an older release.
- `SessionStore` and `CheckpointStore` gain two defaulted methods, `journal()`
  returning `None` and `require_journal()` returning the new typed error.
  Existing implementations compile unchanged.
- `FailureClass::UnsupportedCapability { stage, capability }` and
  `UnsupportedCapability`, built by `RuntimeError::unsupported_capability`. The
  error kind is `Config` and it is not retryable. `FailureClass` was already
  `#[non_exhaustive]`; `UnsupportedCapability` is too.
- External tool dispatch, behind `external-agent`. `ExternalTurnRequest::tools`
  carries an `ExternalToolDispatch` handle, which lists the session's authorized
  tools, less the names given to `RuntimeBuilder::external_excluded_tools`, and
  runs one call at a time through the runtime's tool path. Dispatched calls and
  their results commit to canonical history in order around the backend's text.
  It sits beside the MCP bridge, which is unchanged: `ExternalToolBridge`,
  `runtime_tools` and `external-agent-bridge` keep their meaning, and MCP-bridged
  calls still stay out of history. Also:
  - Internal turns on an external session run on the backend.
  - Tools can read a bounded, volatile log of the backend's own tool
    observations through the session view.
  - `registry.activate` through the handle returns skill instructions.
  - Backends can report non-terminal `Diagnostic` events.
  - An interrupted external turn is finalized without replay.
  - Checkpoints gain the additive `ExternalToolCall` state;
    `CHECKPOINT_SCHEMA_VERSION` and `TURN_TRANSITION_REVISION` are unchanged.

### Changed

- `agent-runtime-core` now enables `serde_json/float_roundtrip`. Cargo unifies
  features, so a host's own `serde_json` parsing becomes exact for every float
  and somewhat slower on float-heavy input. The journal encoding needs it to
  read back the float it wrote.
- `ExternalTurnRequest` gains a `tools` field. A backend test that builds the
  request by hand sets `tools: ExternalToolDispatch::disabled()`.

### Fixed

- A tool call cancelled, or past its deadline, while a tool-output processor
  ran no longer loses its result. The real result, or the cancellation result,
  commits once and `ToolCallCompleted` precedes the terminal event. A
  cancellation result skips the remaining processors.
- A child outcome the model already read through a host delegation tool is no
  longer delivered again by the automatic child-completion turn. The tool
  acknowledges the outcome against its tool call; once that call's non-error
  result commits to the parent's history the outcome leaves the
  automatic-delivery projection and the parent snapshot is saved. An error
  result, or a turn that ends before the result commits, leaves delivery in
  place. The ledger keeps the outcome for inspection.
- Reasoning is now omitted from a request by one rule, applied in one place
  as the request is planned. Reasoning committed to canonical history records
  the provider and model that produced it, and a request omits a reasoning
  part when that producer is another provider or model, or when the part is
  unsigned and belongs to an earlier turn. Reasoning with no recorded
  producer is never treated as foreign: signed it is sent as before, unsigned
  it is dropped once its turn has ended. This replaces the separate step
  that dropped earlier unsigned reasoning before planning. Canonical history
  keeps every part, so LCM entries and checkpoint fingerprints are untouched,
  and an assistant message left empty is never sent as an empty message.
  Gemini accepts unsigned tool calls from earlier turns and still requires a
  signed thought in the active continuation.
- Image parts in a tool result are bounded by their estimated token cost
  rather than the length of their URL, so a large inline image that fits the
  output limit is no longer dropped.
- The release lock resolves `rustls` 0.23.46, clearing RUSTSEC-2026-0346,
  -0347, -0348 and -0349.
## [0.2.1] - 2026-10-08

### Fixed

- An LCM session whose turn was killed between provider steps can be resumed
  again. Each provider step appends to the LCM timeline, but a host with a
  SessionStore and no CheckpointStore saves the session when the turn ends, so
  a process that died mid-turn left the store several appends ahead of the
  saved session. Resume accepted only the exact checkpoint, a pending summary
  successor or one canonical append, and refused such a session on every later
  turn with `LCM DAG revision no longer matches its protected checkpoint`.
  Resume now drops that tail when the checkpoint has no pending summary, the
  summary DAG is exactly the one it recorded and every entry below its
  frontier still matches canonical history. Summary nodes are not changed, and
  any other disagreement is still a conflict. A store without `truncate_from`
  keeps the old behavior.

## [0.2.0] - 2026-10-08

The first tagged release since `v0.1.0`. That tag was cut without a changelog
section of its own, so this section also lists what `v0.1.0` contained.

### Fixed

- The deterministic LCM fallback no longer stores text a model can copy as a
  reply. When both summary attempts were rejected, the fallback kept a cut of
  the source that rendered tool calls as `assistant: call name(args)`. That
  text is later shown to the model as its own earlier message, and a session
  holding many fallback nodes started answering with the literal text
  `call shell({...})` instead of calling the tool. The fallback now renders a
  tool call as `[earlier tool call: name args]` and a result as
  `[earlier tool result: name]`, each on its own line, leaves reasoning out,
  and begins with `[excerpt of earlier conversation, not a summary]` when that
  fits its target. Tool names, capped arguments and capped results are kept.
  `LCM_ALGORITHM_REVISION` is now `agent-runtime-lcm-3` and the default
  deterministic algorithm revision is `lcm-deterministic-head-tail-tools-3`,
  so persisted LCM state rebuilds its derived metadata once on resume.
  Fallback nodes already stored keep their old text. `render_summary_source`
  is unchanged.
- A turn that fails in the middle of a tool step no longer leaves its tool
  calls unanswered in canonical history. The model response requesting them is
  already canonical at that point, so the session was rejected as
  `invalid_pairing` on every later turn, and a host saving the session carried
  that across restarts. Each unanswered call is now closed with an explicit
  error result and is never replayed: at the failure for a host with no
  CheckpointStore, and when the interrupted checkpoint is finalized on the next
  admission for a checkpointed host. Sessions already saved in that state are
  not repaired.
- LCM hard admission with a SessionStore and no CheckpointStore now saves its
  Sensitive pending response and full canonical snapshot before the summary DAG
  CAS. Resume validates and discards an uncommitted intent or adopts its exact
  committed successor without duplicate nodes. Finalized successor state is
  saved before provider admission, and canonical response history is saved
  before terminal LCM append. A staging save failure refuses provider admission. Checkpointed and storeless hosts retain existing behavior;
  no public production API, schema version or store migration changes.

### Breaking

- U.1: `RuntimeBuilder::build()` now rejects static workspace write scopes
  outside an explicitly configured workspace, returning `ErrorKind::Config`
  with `FailureClass::InvalidToolWriteScope(Box<ToolWriteScopeViolation>)`
  carrying tool name, rejected scope, and workspace root.
  Replace declarations such as `with_write("/")` with a scope the workspace
  contains, for example `with_write(workspace.root())` for workspace-wide
  access when the root is contained. Absolute contained paths remain valid;
  standalone registration and builds without a workspace are unaffected.
  Invocation checks remain in place for prepared, argument-dependent scopes.
- U7/U8 (explicit session and timeline lifecycle). Full consumer-break list:
  - `COMMAND_SCHEMA_VERSION` is 2. `StartSession` now requires explicit `mode`
    on the wire; `initial_history` becomes `seed`. Schema 1/unknown legacy
    fields are rejected. Use `create(id, seed)`, `resume(id)` or
    `ephemeral(history)`. `StartSession::with_id` is removed, so a former
    `new().with_id(id)` resume fails to compile; `new()` is an unnamed create.
    `StartSession::from_json(value)` decodes wire payloads and rejects another
    schema version with a typed `Config` error (plain serde decoding still
    fails with a serde error). Resume with any seed returns Conflict; missing
    resume state returns NotFound; create over an ordinary snapshot or protected
    checkpoint returns Conflict. Resume identity floors require resume mode.
    Checkpoint recovery policies remain.
  - Ephemeral disables session/checkpoint loading and writes even when stores
    were configured. Its LCM runs on a volatile in-memory timeline and never
    claims or writes the host timeline bound to its id. `SessionHandle::resumed()`
    reports actual persisted loading. Nyx's per-call history reconstruction maps
    to `ephemeral`.
  - `LcmWriter::claim` is defaulted. The default records nothing: it returns
    `Claimed` for an empty timeline and `LcmClaimResult::Unsupported` for a
    populated one. With it, LCM stays usable: sessions run normally, a session
    resuming its own snapshot continues unfenced, and a fresh binding of a
    populated timeline forks to the resolver's `new_timeline` with a summary
    seed (typed `ForkRequired` without that hook). Explicit Adopt of a fresh
    binding on such a store returns `ForkRequired`. Claim-aware stores must update ownership
    atomically, bump their revision on every ownership change, and reject a
    mutation whose `LcmView::owner()` fence is not the recorded owner (an
    unfenced write to an owned timeline included) with `TimelineOwned`.
    `LcmView` gains `with_owner`/`owner`; the runtime fences every write.
  - Fresh owners cannot silently bind populated timelines; select explicit
    Adopt, Fork or Retire. Adopt claims the next generation before it reads, and
    Adopt with a non-empty seed returns Conflict. A pre-U7 session on an
    unclaimed timeline fails resume with `TimelineOwned { owner: None, .. }`;
    `resume(id).with_lcm_policy(Adopt)` claims generation 1 and continues.
    Default resolver replacement and continuation hooks fail closed; hosts
    opting into rotations must implement durable, idempotent, authorized
    bindings. The Fork and Retire policies durably rebind through `new_timeline`
    before validating the replacement. NewTimeline requires an empty store. An
    unauthorized LCM view now fails at session construction, not first use.
  - The U7 Fork summary is capped by the new public
    `LcmCoordinatorPolicy::fork_summary_max_chars` (default
    `DEFAULT_FORK_SUMMARY_MAX_CHARS`, 16 384), keeps the newest tail, omits
    Secret-classified sources and passes the content guard. Exhaustive
    `LcmCoordinatorPolicy` literals must add the field.
  - `agent-runtime-lcm`: the `testing` module is now `memory` and always
    compiled, and the `test-support` feature is removed; import
    `agent_runtime_lcm::InMemoryLcmStore` or `memory::InMemoryLcmStore`. It
    remains a volatile reference store, not a persistence backend.
  - `LcmError` adds TimelineOwned, LcmDivergence and ForkRequired; update exhaustive
    matches. `RuntimeError` adds optional typed `lcm: Option<Box<LcmFailure>>`; add it to
    Rust literals/destructures; `lcm_failure()` borrows the evidence. RangeOverlap/EntryConflict now retain Conflict kind
    through provider admission, with typed evidence rather than Config strings.
    Below-frontier reconcile fails without truncation. Serialized errors remain
    additive and legacy/future optional LCM evidence is readable.
  - `Runtime::fork_session(ForkSession)` accepts Summary/FromIndex/Empty and
    NewTimeline/Continue. It requires idle durable sources and supersedes parents.
    The resolver hook, replacement emptiness, Continue claim support and the seed
    are validated before any pending intent is written. A later failure rolls the
    intent back while the successor owns nothing durable; otherwise retry the same
    request. `Runtime::abort_fork(parent)` clears an intent a crash left behind
    under the same rule. Default resume refuses pending or superseded parents.
    With LCM, Continue accepts only `Empty` or `FromIndex(0)` (its adopted history);
    a Summary or a later suffix returns Conflict. Use NewTimeline plus Summary for
    bounded topic rotation. Smith `/new` maps to an Empty fork; Forge
    genesis/handoff maps to a Summary/NewTimeline fork.
  - Protected adapters that restrict their first save to admission states must
    additionally accept `TurnCheckpoint::is_session_boundary()` for exact idle
    seed protection. The constructor uses existing Terminal wire data; checkpoint
    schema/transition versions and store trait signatures are unchanged. Ordinary
    Sensitive-state redaction and exact protected retention remain mandatory.
    Compatible exact immutable seeds/pending intents override even newer ordinary
    redacted values; generated U7 Fork seeds are protected before the first turn,
    on the create and the resume path.
    Persisted LCM state adds a defaulted claim generation; U6 tunable rebuilds remain.
  - Forge can remove V149 timeline retirement and stale-LCM-state deletion for
    tunable changes after adopting claims and authorized session/topic forks.
    See `docs/migrations/session-timeline-lifecycle.md` for migration and U9/U10.

- U6 (LCM working sets, one sizer, provider summaries). Consumer-break list:
  - `LCM_ALGORITHM_REVISION` is now `agent-runtime-lcm-2`; persisted LCM state
    from `-1` rebuilds its derived metadata once on resume (see below).
  - `LcmEscalationPolicy::target_tokens` is replaced by
    `leaf_source_target_tokens`, `summary_max_ratio` (default 0.25) and
    `min_reclaim_ratio` (default 0.5). Update struct literals or use
    `..Default::default()`. The struct lost `Eq` (ratio fields are `f64`);
    remove downstream `Eq` bounds. Serialized escalation settings have no
    serde default or alias: old JSON without the new fields fails to
    deserialize and must be migrated. `policy_revision` defaults to
    `lcm-summary-policy-2`.
  - Ratio enforcement: model summaries must meet `summary_max_ratio` and
    `min_reclaim_ratio` at every escalation level, so fewer model outputs are
    accepted than before. The deterministic fallback keeps the base target,
    `min(deterministic_token_cap, source_tokens - 1)`, and is not ratio-capped.
    At the defaults the 0.25 ratio is stricter than the 0.5 reclaim floor, so
    `min_reclaim_ratio` only binds when a host raises `summary_max_ratio` above
    `1 - min_reclaim_ratio`.
  - A leaf the deterministic fallback cannot strictly shrink (one short turn,
    smaller than the fallback's own framing) is widened through the next turn
    instead of wedging compaction (on the hard path up to the active turn;
    idle compaction never widens into the retained recent entries). A summary
    that still cannot fit under hard
    pressure now ends as the structured `cannot_fit` limit error (with
    `summary_attempts` and summary usage metadata) instead of an unstructured
    "cannot fit after escalation" limit.
  - `LcmSummaryAttemptOutcome::NonShrinking` is now reported before
    `OverBudget`: under ratio caps every non-shrinking output is also over
    budget, so the old order made `NonShrinking` unreachable.
  - `LcmPressurePolicy::max_rounds` defaults to 0 (was 3) and `validate`
    accepts 0, which derives the bound. The one shared formula is
    `derive_hard_rounds` (overage above the soft threshold divided by
    `expected_leaf_reclaim_tokens`, plus two), fixed once per admission epoch
    and never above `MAX_DERIVED_HARD_ROUNDS` (64). Positive values remain
    explicit limits. The structured `cannot_fit` error's `max_rounds` now
    reports the effective bound, not the configured 0. Added
    `decide_pressure_with_reclaim`, `derive_hard_rounds`,
    `expected_leaf_reclaim_tokens`, `MAX_DERIVED_HARD_ROUNDS` and
    `LcmEscalationPolicy::expected_reclaim_tokens`.
  - Default sizer: `LcmCoordinatorPolicy::default().sizer` is now the shared
    `RequestSizerAdapter` over the default request sizer, and
    `RuntimeBuilder::lcm` replaces exactly that default with the planner's
    `RequestSizer`. A host-supplied `LcmSizer` is kept as given; it is never
    discarded. With a host sizer and a `WorkingSetPolicy`, measured overhead is
    the planner total minus the host-sized history, so the host sizer should
    approximate the request sizer (or omit it to share). The LCM
    `CharRatioSizer` now counts all content parts (revision
    `char-ratio-content-2`), and non-default context `CharRatioSizer` settings
    get distinct revisions; the default revision is unchanged.
  - `RuntimeBuilder::lcm` registers the coordinator's history projector and
    turn-commit hook at `build()` instead of at call time, because the
    coordinator is rebuilt with the final request sizer and working set.
    Execution order is unchanged: the sealed pipeline orders components by
    declared constraints and then component id, never by registration order.
  - `LcmLifecycleReason` adds `OverheadExceedsTarget`. Exhaustive matches need
    the new arm, and readers of stored events must accept the new
    `overhead_exceeds_target` value. `LcmLifecycleMetadata` adds optional
    `overhead_tokens` and `target_tokens` (serde default, omitted when `None`,
    so stored events still read); struct literals without `..Default::default()`
    and exhaustive destructuring must include them.
  - Revision bump and tuning: LCM tunable policy, sizer, model and algorithm
    changes rebuild derived state from authorized active nodes instead of
    failing with a conflict. Timeline, binding, store schema, classifier and
    guard mismatches remain fail-closed. A protected pending response from
    older tunables is accepted only after source-identity validation against
    canonical history; one from current tunables is validated by recomputing
    its exact plan. No store migration or stale-state deletion is needed.
  - Persistence: private LCM state adds `fixed_overhead_tokens` and
    `hard_round_limit` (both `serde(default)`). Idle LCM batches write the
    redaction-safe extension namespace `runtime.lcm.idle_boundary` (revision
    `lcm-idle-boundary-1`, a fingerprint of the predecessor usage ledger) and
    refresh the exact terminal checkpoint; the namespace is kept, not removed.
    `merge_terminal_checkpoint_snapshot` now accepts a usage ledger skew when
    that marker proves the protected ledger extends the ordinary one with
    semantic-summary records only, and takes the protected LCM state when the
    ordinary copy has a different revision but the same identity fields.
    A failed exact idle checkpoint rolls back the batch's extension state,
    usage records and marker; once the exact checkpoint is saved, an ordinary
    save failure keeps the progress (the checkpoint is its saved counterpart).
- U6 additive API: `LcmCoordinator::with_summary_policy`,
  `ContextPlanner::with_input_cap` and `RunPlanner::with_input_cap`,
  `lcm::RequestSizerAdapter`, `lcm::summarize::render_summary_source`,
  `lcm::LCM_SUMMARY_PURPOSE` (now defined in the LCM crate and re-exported by
  `harness`), `LcmEscalatingSummarizer::can_always_summarize`, and the
  derived-rounds helpers listed above.
- Add `WorkingSetPolicy { target_tokens, hard_tokens }` through
  `RuntimeBuilder::working_set_policy`, measured `fixed_overhead_tokens`, and
  opt-in `soft_on_turn_boundary(bool)`. The planner enforces
  `min(resolved input, hard)`; pressure uses `target - measured overhead`, but
  never less than 25% of the target. When that floor applies the admission
  pass emits `LcmLifecycle { reason: OverheadExceedsTarget }` with the clamped
  thresholds and the new optional `LcmLifecycleMetadata::overhead_tokens`
  (measured overhead) and `target_tokens` (working-set target) fields. A persisted overhead is trusted only until the next plan
  re-measures it. Without a working set, existing budgets remain.
- Add feature `provider-summary` and `ProviderLcmSummaryModel<P: Provider>`
  (re-exported through `harness` and `lcm`) with host-supplied instructions,
  planner-admitted tool-aware map-reduce and aggregate usage.
  `ProviderSummaryLimits` sets a per-call deadline (default 60 s) and an
  operation ceiling (default 10 min); the operation budget is the per-call
  deadline times the calls planned so far, up to the ceiling.
  `with_operation_scope` supplies the host's cancellation and deadline per
  summary operation (`ProviderSummaryScope`), so cancelling one operation never
  poisons the next; `with_clock` replaces the clock. Calls are attributed
  `IdleCompaction` only for idle-boundary summaries, `Ordinary` otherwise.
  Deterministic fallback preserves bounded tool arguments and results. Forge
  can replace its private summarizer and tuning-state deletion; timeline
  ownership/V149 retirement still depends on U7.

See [`docs/migration-0.1.md`](docs/migration-0.1.md) for the full migration.

- `RuntimeError` adds `class`, `retry_after_ms`, `limit_resets_at_ms`, and
  `credential_recovery`. Rust struct literals must supply the new fields;
  exhaustive destructuring must include them or use `..`. Existing JSON stays
  readable in both directions, and context-overflow counts are `Option<u32>`.
  `FailureStage` and `FailureComponent` are non-exhaustive, and
  `FailureComponent` adds `Unknown`, so enum matches need a wildcard arm.
  Actual consumer builds remain a release gate.
- `CachePlan` and `RuntimeEvent::CachePlanChanged` add an optional
  `first_changed_fragment`. Rust struct literals must supply it (`None` is
  fine) and field-exact patterns must bind it or use `..`. JSON without the
  field stays readable, and it is omitted when unknown. The pre-hook tool
  error text now says "before tool normalization" instead of "before tool
  preparation".
- Session manifest retention is now a finite recent window (default 32
  planned steps). `snapshot.manifests` remains an ordered `Vec<TurnManifest>`;
  `RuntimeBuilder::manifest_window(NonZeroUsize)` and
  `SessionHandle::recent_manifests()` expose configuration and the same recent
  suffix. Hosts requiring lifetime audit/replay must archive records. New
  protected checkpoints omit diagnostic manifests and preserve exact execution
  state using a RedactionSafe planned-step boundary record. Legacy JSON remains
  readable; older binaries can reject a new terminal checkpoint paired with
  nonempty ordinary diagnostics. Roll-forward repairs an opaque pre-U3
  under-count when the longer legacy list still proves it, and nonterminal
  crash recovery retains diagnostics from a lagging ordinary snapshot. The
  namespace is exported as `runtime::MANIFEST_BOUNDARY_NAMESPACE`; additive
  fields in its value remain readable. See the retention and downgrade
  migration.
- The removed session-scoped rolling-summary contract is replaced by Lossless
  Context Memory (LCM). Hosts bind an authorized logical timeline and compose
  `LcmCoordinator`; when `.lcm` is configured, resume automatically imports
  valid schema-v1 state only when the coordinator has the legacy protected
  `ArtifactStore` and the runtime has a durable `SessionStore`, validates
  canonical history/artifact/binding identity, and persists the replacement
  before accepting turns. There is no public/manual restore alias or second
  semantic-compaction path.
- `RunManifest` is now manifest schema v2 with redaction-safe lossless LCM
  records and fingerprint semantics. `RunManifest::check_replay_as` returns a
  typed `ReplayMismatch` report covering revision, lossless-record, and
  assembled-context differences, even for a labeled non-equivalent replay;
  strict equivalent replay rejects every such difference. LCM equivalent
  replay must use `check_replay_with_lossless_context` or
  `check_replay_as_with_lossless_context` with the restored lossless records
  and assembled context fingerprint; the revision-only entry points do not
  establish LCM equivalence.
- The old idle semantic-summary API is replaced by
  `SessionHandle::try_idle_compaction()`, which returns metadata only through
  `IdleCompactionAdmission::Accepted { changed, fallback_reason, usage }`
  (or `Busy`/`Shutdown`). No summary body crosses the runtime facade.
- LCM integrations may attach a summary-body `ContentGuard`; its ID/revision
  is a strict checkpoint compatibility boundary and guarded historical state
  fails closed if the guard is removed. `SessionHandle::expand_lcm` provides
  bounded, read-only inspection through the coordinator's host-authorized
  timeline binding and emits metadata-only lifecycle events.

- `RuntimeBuilder::build()` now **requires** a resolvable model profile, via
  `model_profile(..)` or `model_catalog(..)`, and fails otherwise. There is no
  default context window: a runtime that cannot state its model's limits cannot
  enforce a budget, and guessing one is how uncounted context reaches a
  provider.
- Provider requests are derived from an immutable `ContextPlan` instead of being
  assembled from the system prompt, full history, and every registered tool.
  Every context-bearing field is counted before the request is sent, and a turn
  that cannot fit fails before any network I/O rather than at the provider.
- `agent-runtime-prompt` was folded into `agent-runtime-context` and removed;
  its `TokenEstimator`/`CharBasedEstimator` are superseded by `RequestSizer`.
- `Named`/`Registry<T>`/`Sealed<T>` moved to `agent-runtime-registry`. A `Named`
  impl on a foreign type (e.g. `Arc<dyn YourTrait>`) is now an orphan impl and
  needs a local newtype.
- Event `SCHEMA_VERSION` is now `15`. Since the registry-driven v2 baseline,
  tool-call argument projection, delegation, attempt-scoped streaming,
  metadata-only host interaction, lossless child `needs_input`, and
  durability-aligned `PlanUpdated`, durable-child recovery/resume, and
  attempt-attributed prompt-cache evidence each advanced the vocabulary.
  Provider `CacheObservation` read/write fields are now independently
  presence-aware, canonical observations carry request/attempt/cache-plan
  attribution, and `CacheStateChanged` reports the comparable expectation,
  provider observation, saturating shortfall, and confidence. Exhaustive
  provider/event matches must handle the new shapes. Legacy numeric cache
  observations remain readable without fabricating attribution or a miss.
  Version 14 adds the canonical cache-operation lifecycle; version 15 adds the
  metadata-only `LcmLifecycle` event for pressure, admission, escalation,
  commits, fallback, import, expansion, and failure. Golden fixtures retain
  the compatible v5-v11 and v13-v15 wire forms; pre-v5 unattributed output
  deltas are intentionally rejected.
- `SessionHandle::send` and `run` return `Result<TurnHandle, RuntimeError>`.
  `TurnHandle` owns turn-local interruption and completion; use
  `cancel_session` only for terminal session teardown. The compatibility
  `cancel` alias retains terminal semantics.
- `Tool` now separates `spec`, argument/resource `prepare`, and exact
  `invoke(PreparedToolCall, ..)`. `LegacyTool` remains as a conservative
  migration adapter, but cannot claim invocation-specific authority.

### Security

- Provider configuration Debug output now hides all Anthropic extra-header
  values while retaining header names and non-secret settings. Anthropic,
  OpenAI, Responses, HTTP requests, and catalog refreshers also redact URLs
  containing query strings, userinfo, or fragments, using the existing secret
  redaction. API keys and transport header values remain non-disclosing in
  both compact and pretty Debug output; Gemini was already redacted.

- Redact Anthropic in-stream error messages and Anthropic/OpenAI transport
  diagnostics; retain typed error classes and numeric retry hints. Gemini
  transport details and unknown terminal statuses no longer echo provider text
  into printable errors, events, metadata or Debug output. Responses already
  redacts these diagnostic paths.

### Changed

- Anthropic, OpenAI-compatible Chat Completions and Responses now map canonical
  tool names to deterministic, collision-safe 1–64 character wire aliases for
  definitions, named choices and history replay, and restore canonical names in
  model calls. Valid names and unknown model names remain unchanged. OpenAI
  name fragments are assembled before canonical emission when aliases are in
  use. Gemini Interactions retains its native name handling.

- History and LCM accounting do less repeated work per provider call.
  Private history captures share immutable generations instead of copying
  every message (about 4x fewer message copies per call in the benchmark),
  and LCM keeps authorized, revision-bound, process-local token totals so an
  unchanged or appended history only accounts for the new entries. Public
  owned history, request and checkpoint types, serde formats, persisted LCM
  revisions and fingerprints are unchanged. A DAG revision change between
  checkpoint and pressure accounting now fails the turn with the existing
  revision-conflict error instead of accounting against the newer DAG.
  Truncating the stored tail now drops the cached totals, so a later append
  cannot reuse counts for removed entries.
- Integration tests build as fewer binaries: the 20 `agent-runtime` test
  targets are one `integration` target and the four testkit conformance
  targets are one `conformance` target. Every case is kept; the consumer
  targets `consumer_open_forge`, `consumer_smith` and `consumer_nyx` keep their
  names. Run a moved case with `--test integration <module>::` or
  `--test conformance <module>::`.
- `ProviderAttemptFinished` now carries optional zero-based attempt position,
  configured attempt total, and the effective delay before an actually
  admitted retry. Legacy journals deserialize the fields as absent, while
  consumers can distinguish retryable classification from a scheduled retry
  without duplicating runtime backoff or deadline policy.
- The direct loop is a versioned, checkpointable turn machine. Mutable
  planning/cache/activation/extension state is session-owned, and completed
  turns are saved before `TurnCompleted` becomes the durable terminal
  boundary.
- Conversation classification no longer determines provider-wire placement.
  Chronology is preserved within one conversation lane, complete parallel
  tool exchanges are atomic, and the active-turn continuation is required
  during compaction.
- Deterministic structural compaction remains network-free. Persisted semantic
  history compaction now uses LCM's immutable timeline and transactional
  hierarchical summary DAG; committed active nodes are projected back through
  the authoritative context planner with lossless source pointers.
- Live ability routing derives a scoped view and activation epochs per
  session. `registry.search` stages an authorized, dependency-complete bundle
  transactionally and exposes it only after the canonical search result
  commits. Hosts attaching after session startup can inspect the current
  immutable epoch through `SessionHandle::activation_epoch`; live event
  subscriptions cover events emitted after subscription, while persisted
  journals remain authoritative for earlier events and delivery gaps.
- A valid persisted provider-cache baseline is now discarded and rebuilt when
  a resumed session changes model profile or provider cache contract; malformed
  or unknown cache-state schemas still fail closed. Ready terminal hooks can
  record an explicit cancellation without converting it into a failed turn,
  while pending hooks remain cancellation- and deadline-bounded.
- Split the monolithic `agent-runtime` crate into focused, single-responsibility
  crates so consumers (Nyx, Open Forge, Smith) can depend on just the mechanism
  they need. Provider adapters moved from `agent-runtime::provider` into the new
  `agent-runtime-provider` crate; `agent_runtime::provider::*` paths still
  resolve via a re-export, so this is source-compatible.
- The tool registry is now a thin, schema-validating specialization of the
  shared `agent-runtime-registry` collection mechanism, held via a local
  `Named` wrapper; its public API is unchanged.
- Generic registry primitives (`Named`, `Registry<T>`, `Sealed<T>`) moved from
  `agent-runtime-ability` into `agent-runtime-registry`, which owns every
  registry mechanism now; `agent-runtime-ability` re-exports them for
  compatibility. `agent-runtime-ability` is now descriptor-first: bounded
  `AbilityDescriptor`s with affordances/dependencies/conflicts/readiness/risk,
  and lazy policy-checked activation, built on the registry kernel's
  namespaced `RegistryId` identity.
- Folded the standalone `agent-runtime-prompt` crate into `agent-runtime-context`
  before its first release, so the workspace has exactly one token-budget and
  provider-context assembly path. `SystemPromptBuilder::into_fragments` turns
  named prompt sections into versioned `ContextFragment`s (revision, priority,
  and cache class carried through to the authoritative `ContextPlan`); the
  standalone crate's separate `TokenEstimator`/`CharBasedEstimator` was
  dropped in favor of `agent-runtime-context`'s `RequestSizer`/`CharRatioSizer`.

### Added

- Cache diagnostics: `first_changed_fragment` names the first plan segment
  (in plan-segment order) that differs from the committed predecessor,
  including a removed segment, without changing fingerprints, cache
  identities or provider requests.
- `Tool::normalize_arguments`: an identity-default hook that runs before full
  schema validation in both executor paths and on approval edits, so a host
  can accept a model's wrapped arguments while advertising the canonical
  schema. Edited arguments are re-normalized and re-authorized; checkpointed
  prepared actions resume without normalization. For opt-in tools the
  execution-facing call carries the normalized arguments; history keeps the
  raw ones.
- The sealed tool registry reuses each tool's compiled validator instead of
  recompiling it on every call.

- Neutral `FailureClass`, `FailureStage`, and fixed `FailureComponent`
  evidence on runtime errors. Legacy, future, and malformed classification
  evidence cannot make a record unreadable; stages/components have `Unknown`
  fallbacks, invalid optional timing/recovery evidence becomes absent, and zero
  remains explicit. Delegated child failures retain all four evidence fields.
  Provider conversion preserves timing and credential recovery, while private
  request construction retains planner/harness evidence and LCM typed or
  genuine concurrent-revision classifications with the existing coarse kind,
  retryability, error channel, and terminal outcome.
  Classification and timing hints never admit a retry. Frozen error/event/
  child-failure fixtures and all three neutral consumer suites cover the
  contract.
- External agent capability injection: `ExternalCapabilities` (skills, MCP
  servers, tool allowlist, runtime tools) attached with
  `RuntimeBuilder::external_capabilities` and delivered on every
  `ExternalTurnRequest`. Feature `external-agent-bridge` serves the session's
  runtime tools to the CLI as a turn-scoped loopback MCP server whose calls go
  through ordinary authorization and approval.
- `agent-runtime-agent-cli`: `ClaudeCodeBackend` (`claude` feature) and
  `CodexBackend` (`codex` feature) realize those capabilities with each CLI's
  launch-scoped flags, never touching global CLI config. See
  `docs/external-agents.md`.
- Responses adapters now forward bounded model-advertised reasoning efforts,
  including Codex `xhigh`, `max`, and `ultra`, instead of imposing the legacy
  `low`/`medium`/`high` allowlist.
- `agent-runtime-provider/command-provider`, an opt-in process-bounded
  implementation of the canonical provider contract for trusted,
  consumer-owned model CLI codecs. It provides exact capability validation,
  shell-free direct argv, canonical executable/cwd resolution, a cleared and
  explicit child environment, redacted config/attempt diagnostics, bounded
  stdin/stdout/stderr, typed machine-output decoding, explicit compatibility
  probing, and cancellation/deadline/drop-safe process-group cleanup. Runtime
  retains canonical history, tools/MCP, approvals, retries, and events; named
  Codex/Claude/other adapters and Smith configuration remain consumer work.
- `agent-runtime-cli`, an isolated reference host that installs the
  `agent-runtime run` command for one in-process turn. It supports the
  first-party provider adapters, explicit model limits, positional or piped
  prompts, credential-by-environment configuration, assistant-text or
  canonical JSONL streaming, exact-origin HTTPS transport with restricted
  address and redirect denial, Ctrl-C interruption, and stable process exits.
  It now accepts one explicit strict version-1 TOML file for existing run
  defaults and trusted local stdio MCP definitions. Static inspection,
  per-run server consent, exact per-run tool approval, minimal child
  environment mapping, conservative tool authority, optional/required failure
  handling, and bounded connection shutdown keep a file from authorizing its
  own process or tools. The CLI package declares Rust 1.88 for the official MCP
  SDK while embeddable packages retain Rust 1.86. Interactive chat,
  persistence, remote MCP/OAuth, ambient config discovery, daemons, and
  consumer policy remain outside this command.
- `agent-runtime-lcm`, a store- and provider-neutral package for immutable
  logical timelines, transactional leaf/condensed summary DAGs, deterministic
  tool-exchange-safe planning, bounded expansion, soft/hard pressure decisions,
  and three-stage convergence-guaranteed summarization. The runtime facade
  re-exports it as `agent_runtime::lcm`.
- Native stateless OpenAI Responses provider, first fixture-verified against
  xAI Grok: bounded input-item encoding, session-keyed implicit prompt caching,
  encrypted reasoning replay, function-call streaming, structured output,
  usage/cache normalization, terminal fencing, and renewable bearer
  credentials. Provider-side storage, background responses, and hosted tools
  remain rejected before I/O.
- Native Google Gemini Interactions adapter over injected `HttpTransport`, with
  stateless `store=false` history replay, renewable `x-goog-api-key`
  credentials, bounded native request/stream types, function and multimodal
  result translation, structured output, usage/cache normalization, and exact
  signed-thought continuation. Vertex AI, hosted tools, provider storage, and
  live-network tests remain outside the shared runtime.
- Host-injected renewable provider credentials through
  `ProviderCredentialSource`, with optional lease expiry, opaque exact-revision
  invalidation, static API-key compatibility, cancellation/deadline bounds,
  and one attempt-visible pre-output authentication recovery replay. OAuth
  ceremony and credential persistence remain host policy, and credential
  material is excluded from runtime observability and persistence.
- Typed active-turn steering: `SessionHandle::steer_current_turn` admits
  bounded FIFO `UserInput` against an optional expected `TurnId`, returns a
  stable `SteerReceipt`, and retains caller input in structured rejection.
  Inputs commit only at protected provider/tool boundaries and continue under
  the same logical turn; metadata-only `TurnSteerCommitted` and
  `TurnSteerDiscarded` events make disposition explicit without exposing raw
  content. Atomic drain-or-close prevents acceptance after a terminal fence,
  while cancellation discards before `TurnCompleted`.
- `GoalAdmissionGate` lets an interactive host defer idle-only automatic goal
  continuation while process-local real-user work is pending. It does not
  interrupt or pause an already-serving goal turn.
- Protected `CheckpointStore` records for accepted input, assembled model
  responses, pending approvals/interactions, raw tool outcomes, every
  canonical tool result, and terminal publication. Recovery never implicitly
  replays an indeterminate provider call or tool side effect.
- Invocation-specific prepared authority: canonical arguments, exact
  `SecurityResource`, typed permission bounds, scheduler effects, approval
  display, and a preparation fingerprint all describe the same immutable
  action. Edited approval input restarts preparation and authorization.
- Phase-specific ordered harness contracts for tool views, context, history
  projection, model options, tool output, and turn commits. Components receive
  immutable views, return explicit patches, and are bounded by turn
  cancellation/deadlines.
- Standard harness components: typed checkpointed todos with `PlanUpdated`,
  descriptor-first lazily verified skills, bounded memory contribution,
  session-private artifact offloading plus authorized paginated
  `artifact.read`, structured questionnaire interaction, and Lossless Context
  Memory coordination. Persistent goals add
  descriptor-first `get_goal`/`create_goal`/`update_goal`, optimistic typed
  host controls, provider-evidence accounting, and a process-scoped conditional
  continuation controller with no synthetic user history.
- Lossless delegated task outcomes, including typed child `needs_input`
  handoff without a root broker, deterministic multi-child delivery, and
  follow-up reuse of the same child session.
- Agent delegation (`add-agent-delegation-runtime`): a neutral
  `DelegationCoordinator` spawns children as full runtime sessions built by a
  host `ChildRuntimeFactory`, with spawn/list/follow-up/wait/result/stop
  addressed by stable `ChildId`. Depth-one is enforced fail-closed (child
  views lose delegation tools; a child session cannot construct a
  coordinator), spawn/follow-up/stop pass the composed authorization path
  under the host-covered `agent.delegate` permission, per-parent and shared
  capacity are reject-by-default with an explicit queue policy. Hosts that do
  not provide both child stores retain process-ephemeral behavior. With both
  stores, bounded parent-owned records retain stable child/session identity,
  cumulative limits, policy fingerprints, and safe checkpoint watermarks;
  restored children remain dormant until an explicit new-turn `follow_up` or
  exact-checkpoint `resume`. Unsafe in-flight provider checkpoints fail closed,
  competing in-process coordinators are rejected, and host lifecycle leases
  remain the cross-process boundary. The provider-free `recover()` pass
  reconciles a protected child checkpoint newer than its parent catalog after
  abrupt process loss before child commands are accepted. Returned child
  questionnaires live in protected extension state and can be re-queued after
  restart without provider work. Attributed child
  lifecycle events (`ChildSpawned` … `ChildFailed`) join the event vocabulary
  (`SCHEMA_VERSION` is now `10`); the completed event carries the child's
  final result so coalescing can never drop it.
- Event schema v10 adds metadata-only `InternalTurnStarted` and
  durability-aligned `GoalUpdated` projections. Checkpoint schema/revision v2
  records attributed internal accepted input while retaining ordinary user
  turn compatibility.
- Event schema v11 adds metadata-only active-turn steering dispositions and a
  persisted steer identity floor. Existing snapshot reads default the new
  counter safely; consumers matching `RuntimeEvent` exhaustively must handle
  both disposition variants.
- Safe-boundary content injection: `SessionHandle::inject` queues bounded
  host content (`RuntimeBuilder::injection_queue_limit`, default 64) that the
  driver introduces only at provider/tool boundaries — never mid-stream —
  with structured overflow for coalescable items and guaranteed delivery for
  must-deliver items (e.g. final child results).
- Testkit: a delegation conformance suite (lifecycle ordering, depth
  rejection, fail-closed coverage, capacity, scoped views, stop/teardown
  cancellation propagation) and safe-boundary injection integration tests.
- Reasoning preservation: the driver retains streamed reasoning as
  `ContentPart::Reasoning` history parts for the turn that produced it
  (merging consecutive same-`redacted` deltas, placed ahead of visible text
  and tool calls), sheds prior-turn unsigned reasoning when the next user turn
  starts, and retains signed provider continuation—including signature-only
  blocks—across serialization and replay. The OpenAI-compatible adapter serializes non-redacted reasoning as
  `reasoning_content` on assistant wire messages — required by
  OpenAI-compatible thinking models (e.g. Z.AI GLM) during tool-call
  continuations — and never serializes redacted reasoning. Compaction strips
  prior-turn unsigned reasoning as its cheapest first stage but never
  truncates signed continuation content.
- `ContextPlanned` gains `input_tokens` (the counted consumption,
  `serde(default)` for journals written before the field existed) and
  `ContextPlan::input_budget()` exposes the enforced budget.
- `TurnCompleted` gains `visible_output`: `false` flags a reasoning-only
  completion so hosts can react instead of showing nothing. Serialized only
  when `false`; ordinary turns and old journals keep the previous wire shape.
- `ContentPart::Reasoning` gains an optional `signature` for providers that
  sign thinking blocks; absent from the wire when unset, and dropped by
  tool-output truncation whenever the signed text is altered.
- Provider conformance now covers reasoning: adapters must normalize
  streamed reasoning identically and accept continuation requests carrying
  reasoning history back (`assert_normalized_reasoning_stream`), and the
  OpenAI adapter's wire echo of `reasoning_content` is asserted end to end.
- `agent-runtime-registry`: the dependency-light registry kernel — namespaced
  `RegistryId`/`RegistryDomain` identity, `RegistryRevision`/`RegistrySource`/
  `EntryProvenance`, layered sealing with deterministic conflict/override
  rules, bounded searchable `RegistryCard`s, scoped `RegistryView`s, stable
  `Fingerprint`s, and the generic `Named`/`Registry<T>`/`Sealed<T>` collection.
  Std-only by default; `serde` adds (de)serialization.
- `agent-runtime-provider`: the provider mechanism (injectable HTTP transport,
  SSE normalization, OpenAI-compatible adapter, deterministic fake, and the
  retry/backoff classifier) as its own crate depending only on
  `agent-runtime-core`.
- `agent-runtime-context`: the authoritative context engine — versioned
  `ContextFragment`s, complete provider-wire token accounting via
  `RequestSizer`/`CharRatioSizer`, structural compaction, cache-aware planning,
  and the immutable `ContextPlan` that is the exclusive source of provider
  messages/tools/reserves/counts. Includes the folded-in composable
  system-prompt mechanism (`SystemPromptBuilder` and its section types).
  Deterministic and network-free; semantic summarization is coordinated above
  it by the runtime harness.
- `agent-runtime-obs`: an observability facade over the neutral event envelope —
  an async `EventSink` trait, `FanoutSink`, a `SinkObserver` bridge onto the
  runtime's observer hook, a `drive` pump for the async event stream, an
  `ObsRow` SQL projection, and feature-gated `CliSink` (default), `FileSink`
  (JSONL), and `SqliteSink` (opt-in) sinks.
- `agent-runtime` re-exports `registry`, `ability`, `provider`, and `context`
  directly, and `obs` behind an opt-in feature, for one-stop consumption.
- Rust 2024 workspace with `agent-runtime-core`, `agent-runtime`, and
  `agent-runtime-testkit` (minimum supported Rust version 1.86).
- Host-neutral core contracts: neutral IDs, messages/content, structured
  errors, cancellation, deadlines, redaction-safe metadata, versioned events,
  and disjoint usage counters with per-counter provenance.
- Host adapter traits: `Provider`, `Tool`, `ApprovalPolicy`, `Workspace`,
  `SessionStore`, `SecretStore`, `EventObserver`, and `Clock`.
- Provider runtime: capability/model descriptors, normalized requests, typed
  streaming events, a deterministic fake adapter, a configurable
  OpenAI-compatible adapter over an injectable HTTP transport, and an
  attempt-recording retry wrapper.
- Tool + agent execution: deterministic tool registry with name-conflict
  validation, fail-closed approval and workspace enforcement, side-effect-aware
  scheduling, and one canonical direct provider/tool loop with configured
  limits.
- Embeddable runtime facade: `RuntimeBuilder`, `Runtime`, and `SessionHandle`
  with injected host services, versioned commands/events, concurrent
  subscribers, cancellation propagation, and bounded shutdown.
- `agent-runtime-testkit`: fake clock, event recorder, temporary workspace, and
  reusable conformance suites (provider, tool, runtime, cancellation,
  event-schema, shutdown) plus neutral consumer adapter fixtures.

### Fixed

- Anthropic preserves non-empty initial tool input when no JSON deltas arrive;
  any JSON delta supersedes initial input. Compatible-gateway `[DONE]` stream
  endings are tolerated, and image data URIs with an empty media type or
  payload fail as BadRequest before transport I/O, including tool-result images.
- OpenAI-compatible JSON error envelopes now preserve authentication,
  rate-limit/quota, and invalid-request classifications instead of always
  becoming retryable server errors. Pre-output authentication failures
  invalidate the exact credential revision once; errors after semantic output
  do not trigger credential recovery. Rate-limit retry hints are retained,
  unknown errors remain server failures, and provider bodies stay redacted.
- LCM hard compaction no longer wedges a session behind one oversized agentic
  turn. Leaf planning only cuts at user boundaries, so a single turn whose
  tool loop outgrew `leaf_target_tokens` (many tool rounds, no user message
  inside) could never be planned: every admission backed up to the frontier
  and failed with "LCM context cannot fit after bounded hard compaction",
  forever. The same wedge hit a turn that reached into the
  `retain_recent_entries` tail. When the oldest raw turn cannot be cut, it is
  now taken whole as one oversized leaf.
- A tool call that breaks a registered tool's schema is now answered instead
  of fatal. The stream boundary rejected it as a malformed stream, which
  failed the whole turn, while the executor -- which already validates the
  same arguments -- would have returned a canonical tool error naming the
  offending property. A model that makes the mistake deterministically (an
  extra discriminator property on every attempt, say) could never get past
  its first tool call. Arguments that are not an object at all, where the
  schema requires one, remain a malformed stream.
- Shedding a prior turn's unsigned reasoning is now a projection onto the
  model-facing request instead of a rewrite of canonical history. Rewriting
  history between turns diverged it from the immutable LCM entries and the
  protected checkpoint that fingerprinted them, so the second turn of any
  session whose provider streams unsigned reasoning (every OpenAI-compatible
  thinking endpoint, z.ai GLM among them) failed closed with "LCM canonical
  history no longer matches its protected checkpoint" and stayed wedged.
  Messages are projected one for one, so an assistant message that carried
  nothing but shed reasoning arrives empty; the OpenAI-compatible wire drops
  it rather than sending a blank assistant line.
- The release lock now resolves `rustls` 0.23.45 and `rustls-webpki` 0.103.15,
  clearing RUSTSEC-2026-0285 before publication.
- `ContextPlanned::input_budget_tokens` now reports the enforced input budget
  it was always documented as, instead of the counted consumption (which
  moved to the new `input_tokens` field).

### Provenance
- Reusable provider, agent-loop, and tool mechanisms were adapted from the Nyx
  project. See `PROVENANCE.md` for the donor revision and path mappings.
