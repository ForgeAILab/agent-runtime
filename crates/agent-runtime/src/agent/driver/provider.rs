use super::turn::await_harness_phase;
use super::*;

fn cache_fragment_diagnostic(id: Option<&str>) -> Option<String> {
    id.filter(|id| {
        !id.is_empty()
            && id.len() <= 256
            && id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
            })
    })
    .map(str::to_owned)
}

fn project_request_divergence(
    mut report: agent_runtime_core::event::RequestDivergence,
) -> agent_runtime_core::event::RequestDivergence {
    report.previous_fragment_id = cache_fragment_diagnostic(report.previous_fragment_id.as_deref());
    report.current_fragment_id = cache_fragment_diagnostic(report.current_fragment_id.as_deref());
    report
}

/// A pending coalesced `TextDelta` buffer, anchored to the clock instant its
/// first byte since the last flush arrived (used to test the coalescing
/// window).
struct PendingDelta {
    text: String,
    started_at: Timestamp,
}

/// As [`PendingDelta`], plus the `redacted` flag every byte in the buffer
/// shares. A buffer never mixes redacted and plain reasoning — see
/// [`DeltaCoalescer::push_reasoning`].
struct PendingReasoning {
    text: String,
    redacted: bool,
    started_at: Timestamp,
}

/// The exact cache-plan projection that was used to derive one provider
/// request. It travels with the request into every retry attempt so cache
/// evidence cannot be joined to a neighboring turn's plan event by accident.
#[derive(Debug, Clone)]
pub(super) struct ProviderCacheProjection {
    /// The exact cache-plan fingerprint.
    pub(super) cache_plan: Fingerprint,
    /// Exact opaque identity used by the provider request.
    pub(super) cache_identity: Option<CacheIdentity>,
    /// The comparable provider-request expectation, if a predecessor exists.
    pub(super) expected_read_tokens: Option<u64>,
    /// Confidence in the planner's token count.
    pub(super) confidence: EstimationConfidence,
    /// Whether the provider can reuse a stable prompt prefix.
    pub(super) provider_cache_supported: bool,
}

/// A request plus the cache-plan projection from which it was built.
#[derive(Debug, Clone)]
pub(super) struct PlannedProviderRequest {
    /// The immutable plan that produced the request. Retained only until the
    /// provider-start boundary so cache maintenance can be bound to exactly
    /// the plan Runtime committed, never to a rebuilt prompt.
    pub(super) plan: ContextPlan,
    pub(super) request: ProviderRequest,
    pub(super) cache: Option<ProviderCacheProjection>,
    pub(super) cache_plan: Option<CachePlan>,
}

/// Resolves one normalized cache observation against the exact plan that
/// produced the request. The provider-reported values remain separate from
/// `missed_tokens`, which is derived evidence and never enters `UsageDelta`.
fn resolve_cache_state(
    projection: &ProviderCacheProjection,
    observation: Option<(Option<u64>, Option<u64>)>,
    cache_reporting_supported: bool,
) -> (
    CacheState,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
) {
    let (observed_read_tokens, observed_write_tokens) = observation.unwrap_or((None, None));

    if !projection.provider_cache_supported {
        return (
            CacheState::Unsupported,
            projection.expected_read_tokens,
            observed_read_tokens,
            observed_write_tokens,
            None,
        );
    }
    // A provider that does not declare cache reporting cannot turn an
    // unexpected omission (or even an adapter-local observation) into a
    // canonical hit/miss claim.
    if !cache_reporting_supported || observation.is_none() {
        return (
            CacheState::Unknown,
            projection.expected_read_tokens,
            observed_read_tokens,
            observed_write_tokens,
            None,
        );
    }

    let missed_tokens = projection
        .expected_read_tokens
        .zip(observed_read_tokens)
        .map(|(expected, observed)| expected.saturating_sub(observed));
    let miss_observed = missed_tokens.is_some_and(|missed| missed > 0);
    let warm_observed = observed_read_tokens.is_some_and(|read| read > 0)
        || observed_write_tokens.is_some_and(|write| write > 0);
    let state = if miss_observed {
        CacheState::MissObserved
    } else if warm_observed {
        CacheState::WarmObserved
    } else {
        CacheState::Eligible
    };
    (
        state,
        projection.expected_read_tokens,
        observed_read_tokens,
        observed_write_tokens,
        missed_tokens,
    )
}

/// Selects one explicit refresh cause from presence-aware provider fields.
/// When both fields are present, prefer a cause whose model contract declares
/// it refreshing retention; otherwise retain the provider's write/read
/// ordering without inventing a touch for explicit zero values.
fn correlated_refresh_cause(
    contract: &agent_runtime_core::provider::ProviderCacheContract,
    read_tokens: Option<u64>,
    write_tokens: Option<u64>,
) -> Option<CacheRefreshCause> {
    let read = read_tokens.is_some_and(|tokens| tokens > 0);
    let write = write_tokens.is_some_and(|tokens| tokens > 0);
    match (
        read && contract.retention.refreshes(CacheRefreshCause::Read),
        write && contract.retention.refreshes(CacheRefreshCause::Write),
    ) {
        (true, _) => Some(CacheRefreshCause::Read),
        (_, true) => Some(CacheRefreshCause::Write),
        (false, false) if write => Some(CacheRefreshCause::Write),
        (false, false) if read => Some(CacheRefreshCause::Read),
        _ => None,
    }
}

/// One coalesced presentation delta ready to become a `RuntimeEvent`.
enum CoalescedDelta {
    Text(String),
    Reasoning { text: String, redacted: bool },
}

/// Whether `started_at` is far enough behind `now` to force a flush
/// regardless of accumulated size — the mechanism that lets a slow trickle
/// (deltas further apart than the window) emit promptly with no added
/// latency, since it is re-checked on every arriving delta rather than by a
/// timer task.
fn window_elapsed(started_at: Timestamp, now: Timestamp, window_ms: u64) -> bool {
    now.as_millis().saturating_sub(started_at.as_millis()) >= window_ms
}

/// Batches per-token `TextDelta`/`ReasoningDelta` provider events into fewer,
/// larger `RuntimeEvent`s before they reach the broadcast channel.
///
/// Measured from real session journals: a provider's SSE decode can flush
/// over a thousand sub-5-byte deltas within one millisecond (one per model
/// token), and one `RuntimeEvent` per delta overruns the bounded broadcast
/// buffer — a lagged subscriber silently drops events (see `emitter.rs`'s
/// `RecvError::Lagged` handling). Coalescing changes only what is *emitted*;
/// canonical accumulation (`text`, `reasoning`, `assembler`, `usage`) stays
/// per-delta exactly as before, in the caller.
///
/// Invariant: after any `push_text`/`push_reasoning` call returns, at most
/// one of the two pending buffers is non-empty — each push flushes the
/// *other* kind first, so a provider that interleaves text and reasoning
/// keeps their exact relative order in the emitted stream.
struct DeltaCoalescer {
    bytes_threshold: usize,
    window_ms: u64,
    pending_text: Option<PendingDelta>,
    pending_reasoning: Option<PendingReasoning>,
}

impl DeltaCoalescer {
    fn new(bytes_threshold: usize, window_ms: u64) -> Self {
        Self {
            bytes_threshold,
            window_ms,
            pending_text: None,
            pending_reasoning: None,
        }
    }

    /// Whether a buffer holding `len` bytes since `started_at` is already due
    /// for a flush as of `now` — checked on the *existing* pending buffer
    /// before a new same-kind delta is allowed to merge into it. Without this
    /// pre-merge check, a trickle (each delta arriving after the window has
    /// already elapsed on the previous one) would keep absorbing new text
    /// into a buffer that was already due, adding latency a slow stream is
    /// never supposed to see; checking before merging instead flushes the
    /// prior delta on its own and starts a fresh buffer for the new one.
    fn due(&self, len: usize, started_at: Timestamp, now: Timestamp) -> bool {
        len >= self.bytes_threshold || window_elapsed(started_at, now, self.window_ms)
    }

    /// Accepts one `TextDelta`'s text, returning zero or more deltas ready to
    /// emit, in order. A pending reasoning buffer always flushes first, even
    /// on an empty `text`, so relative order survives a kind switch.
    fn push_text(&mut self, text: &str, now: Timestamp) -> Vec<CoalescedDelta> {
        let mut out = Vec::new();
        if let Some(pending) = self.pending_reasoning.take() {
            out.push(CoalescedDelta::Reasoning {
                text: pending.text,
                redacted: pending.redacted,
            });
        }
        if text.is_empty() {
            return out;
        }
        if self
            .pending_text
            .as_ref()
            .is_some_and(|pending| self.due(pending.text.len(), pending.started_at, now))
            && let Some(pending) = self.pending_text.take()
        {
            out.push(CoalescedDelta::Text(pending.text));
        }
        match &mut self.pending_text {
            Some(pending) => pending.text.push_str(text),
            None => {
                self.pending_text = Some(PendingDelta {
                    text: text.to_string(),
                    started_at: now,
                })
            }
        }
        // The delta just merged in may itself have crossed the byte
        // threshold (including a single delta at or past it on its own);
        // the window cannot have moved within this same synchronous call, so
        // only the size half of `due` needs rechecking here.
        if self
            .pending_text
            .as_ref()
            .is_some_and(|pending| pending.text.len() >= self.bytes_threshold)
            && let Some(pending) = self.pending_text.take()
        {
            out.push(CoalescedDelta::Text(pending.text));
        }
        out
    }

    /// Accepts one `ReasoningDelta`'s text and `redacted` flag, returning
    /// zero or more deltas ready to emit, in order. A pending text buffer
    /// always flushes first (kind switch), and a pending reasoning buffer
    /// whose `redacted` flag differs — or that is already due per
    /// [`DeltaCoalescer::due`] — flushes before the new delta can merge into
    /// it. Merging across a `redacted` change would blur an encrypted
    /// payload into plain text, or vice versa, in the emitted stream.
    fn push_reasoning(
        &mut self,
        text: &str,
        redacted: bool,
        now: Timestamp,
    ) -> Vec<CoalescedDelta> {
        let mut out = Vec::new();
        if let Some(pending) = self.pending_text.take() {
            out.push(CoalescedDelta::Text(pending.text));
        }
        if text.is_empty() {
            return out;
        }
        let must_flush = self.pending_reasoning.as_ref().is_some_and(|pending| {
            pending.redacted != redacted || self.due(pending.text.len(), pending.started_at, now)
        });
        if must_flush && let Some(pending) = self.pending_reasoning.take() {
            out.push(CoalescedDelta::Reasoning {
                text: pending.text,
                redacted: pending.redacted,
            });
        }
        match &mut self.pending_reasoning {
            Some(pending) => pending.text.push_str(text),
            None => {
                self.pending_reasoning = Some(PendingReasoning {
                    text: text.to_string(),
                    redacted,
                    started_at: now,
                })
            }
        }
        if self
            .pending_reasoning
            .as_ref()
            .is_some_and(|pending| pending.text.len() >= self.bytes_threshold)
            && let Some(pending) = self.pending_reasoning.take()
        {
            out.push(CoalescedDelta::Reasoning {
                text: pending.text,
                redacted: pending.redacted,
            });
        }
        out
    }

    /// Milliseconds left before a pending buffer is due, or `None` when
    /// nothing is pending.
    ///
    /// The window is otherwise only re-examined when the *next* delta
    /// arrives, which is fine for a stream that keeps producing and wrong for
    /// one that stalls: a provider that emits a sentence and then goes quiet
    /// mid-stream would leave that sentence's tail invisible until the stream
    /// finally ended. The caller waits at most this long for the next event
    /// before flushing, which bounds the tail's latency by the window instead
    /// of by the provider's silence.
    fn pending_window_remaining_ms(&self, now: Timestamp) -> Option<u64> {
        let started_at = match (&self.pending_text, &self.pending_reasoning) {
            (Some(pending), _) => pending.started_at,
            (None, Some(pending)) => pending.started_at,
            (None, None) => return None,
        };
        let elapsed = now.as_millis().saturating_sub(started_at.as_millis());
        Some(self.window_ms.saturating_sub(elapsed))
    }

    /// Flushes both buffers unconditionally, in order. Called before any
    /// non-delta `RuntimeEvent` and on every stream exit path (end, error,
    /// cancellation) so pending text is never silently dropped.
    fn drain(&mut self) -> Vec<CoalescedDelta> {
        let mut out = Vec::new();
        if let Some(pending) = self.pending_text.take()
            && !pending.text.is_empty()
        {
            out.push(CoalescedDelta::Text(pending.text));
        }
        if let Some(pending) = self.pending_reasoning.take()
            && !pending.text.is_empty()
        {
            out.push(CoalescedDelta::Reasoning {
                text: pending.text,
                redacted: pending.redacted,
            });
        }
        out
    }
}

impl Driver {
    pub(super) fn finish_cancelled(
        &self,
        emitter: &EventEmitter,
        turn: &Option<TurnId>,
        turn_cancel: &Cancellation,
        visible_output: bool,
    ) {
        let reason = turn_cancel.reason().unwrap_or(CancelReason::UserRequested);
        emitter.emit(
            turn.clone(),
            RuntimeEvent::TurnCompleted {
                finish: TurnFinish::Cancelled { reason },
                visible_output,
            },
        );
    }

    /// Compiles the turn's context into a plan and derives the provider
    /// request from it.
    ///
    /// The plan is the sole authority: everything the request carries was
    /// counted against the model's budget first, and the loop has no path that
    /// appends to a request afterwards. Sampling, reasoning, structured output,
    /// and output limits are request *options* rather than context, so they are
    /// applied on top of the plan's messages and tools without adding anything
    /// the plan did not account for.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn build_request(
        &self,
        machine: &mut TurnMachine,
        history: &Arc<[Message]>,
        emitter: &EventEmitter,
        turn: &Option<TurnId>,
        state: &Arc<Mutex<SessionState>>,
        execution: &SessionExecutionContext,
        turn_id: &TurnId,
        active_history_start: usize,
        pin_internal_input: bool,
        step: u32,
        cancel: &Cancellation,
        deadline: Deadline,
    ) -> Result<Option<PlannedProviderRequest>, RequestBuildError> {
        crate::journal_profile_scope!("rt.runtime.build_request", {
            let planner = self.planner(execution);
            if self.route_planner.is_some()
                && !planner
                    .profile()
                    .input_modalities
                    .contains(&agent_runtime_core::catalog::Modality::Image)
                && history
                    .iter()
                    .any(|message| super::fallback::contains_images(&message.content))
            {
                return Err(RequestBuildError::Incompatible(
                    "fallback model cannot accept the request's images",
                ));
            }
            debug_assert_eq!(
                execution.active_history_start(turn_id),
                Some(active_history_start),
                "the active turn boundary must remain stable across provider calls"
            );
            let internal_input = execution.active_internal_input(turn_id);
            let interaction_ready = match execution.interaction_disposition {
                InteractionDisposition::DirectHost => {
                    self.interaction_broker.readiness() == InteractionReadiness::Ready
                }
                InteractionDisposition::ReturnToParent => true,
                InteractionDisposition::Unavailable => false,
            };
            let mut revisions = planner.revisions().clone();
            revisions.harness_pipeline = self.harness.fingerprint().clone();
            let mut activation = Vec::new();
            let mut contributed = Vec::new();
            let summary_seed = execution
                .extension_state
                .lock()
                .expect("session extension state poisoned")
                .get(crate::runtime::fork::SUMMARY_SEED_NAMESPACE)
                .cloned();
            if let Some(fragment) = crate::runtime::fork::summary_fragment(summary_seed.as_ref())
                .map_err(harness_context_error)?
            {
                contributed.push(fragment);
            }
            if let (Some(runtime), Some(abilities)) = (&self.live_abilities, &execution.abilities) {
                runtime.apply_pending(abilities, emitter, turn);
                let user_text = internal_input
                    .as_ref()
                    .map(|input| input.content.clone())
                    .or_else(|| history.get(active_history_start).map(Message::joined_text))
                    .unwrap_or_default();
                runtime
                    .ensure_initial_activation(abilities, &user_text, emitter, turn)
                    .map_err(harness_context_error)?;
                let epoch = abilities.current_epoch();
                revisions.registry_snapshot = runtime.snapshot_fingerprint();
                revisions.scoped_view = abilities.view_fingerprint();
                revisions.activation = epoch.fingerprint().clone();
                activation = epoch
                    .activated()
                    .iter()
                    .map(|(id, revision)| ActivatedCapability::new(id.clone(), revision.clone()))
                    .collect();
            }

            let flat_summary = self
                .harness
                .turn_commit()
                .iter()
                .find_map(|hook| hook.flat_summary());
            let history_view = history.clone();
            let mut history_offset = 0usize;
            let mut projected_active_start = active_history_start;
            let mut semantic_provenance = Vec::new();
            for projector in self.harness.history() {
                let descriptor = projector.descriptor();
                let component_state = execution
                    .extension_state
                    .lock()
                    .expect("session extension state poisoned")
                    .get(descriptor.id().as_str())
                    .cloned();
                let view = HistoryView {
                    session: emitter.session().clone(),
                    turn: turn_id.clone(),
                    history: history_view.clone(),
                    active_history_start,
                    state: component_state,
                };
                let projection = await_harness_phase(
                    async {
                        if descriptor.id().as_str() == SEMANTIC_SUMMARY_COMPONENT_ID
                            && let Some(flat) = flat_summary
                        {
                            flat.project_history(&view, Some(&execution.history_generations))
                        } else {
                            projector.project(&view).await
                        }
                    },
                    cancel,
                    deadline,
                    self.clock.clone(),
                    "projecting semantic history",
                )
                .await
                .map_err(harness_context_error)?;
                validate_history_projection(
                    history,
                    active_history_start,
                    &projection,
                    descriptor.id().as_str() == SEMANTIC_SUMMARY_COMPONENT_ID,
                )
                .map_err(harness_context_error)?;
                for i in projection.retained_users {
                    let message = &history[i];
                    let kind = if i == active_history_start {
                        FragmentKind::UserInput
                    } else {
                        FragmentKind::History
                    };
                    contributed.push(
                        ContextFragment::new(
                            format!("history:{i}"),
                            kind,
                            FragmentSource::History,
                            RegistryRevision::from_content(message.joined_text()),
                            FragmentContent::Message(message.clone()),
                        )
                        .with_sensitivity(Sensitivity::Internal)
                        .with_cache_class(CacheClass::Stable)
                        .with_position(ContextPosition::new(ContextLane::Conversation, i as u64)),
                    );
                }
                history_offset = projection.omit_prefix;
                projected_active_start = active_history_start.saturating_sub(history_offset);
                semantic_provenance = projection.provenance;
                contributed.extend(projection.summaries);
            }
            let projected_history = &history[history_offset..];

            if let Some(input) = &internal_input {
                let rendered = serde_json::to_string(input).map_err(|error| {
                    ContextError::compaction(format!(
                        "internal turn input could not be rendered: {error}"
                    ))
                })?;
                let sensitivity = match input.source.sensitivity {
                    InternalTurnSensitivity::Public => Sensitivity::Public,
                    InternalTurnSensitivity::Sensitive => Sensitivity::Sensitive,
                };
                let mut fragment = ContextFragment::new(
                    format!("internal-turn:{}", turn_id.as_str()),
                    FragmentKind::Continuation,
                    FragmentSource::Host,
                    RegistryRevision::from_content(rendered.as_bytes()),
                    FragmentContent::Text(rendered),
                )
                .with_position(ContextPosition::new(ContextLane::TailContext, 0))
                .with_cache_class(CacheClass::NoCache)
                .with_sensitivity(sensitivity);
                if pin_internal_input {
                    // Keep the original instruction before this turn's first
                    // response, not after each newly delivered child result.
                    fragment = fragment
                        .with_position(ContextPosition::new(
                            ContextLane::Conversation,
                            active_history_start as u64,
                        ))
                        .with_priority(i32::MIN);
                }
                contributed.push(fragment);
            }

            // An advanced semantic projection is a prefix rebuild. Replaying
            // the same summary on subsequent requests is not a new compaction.
            let instructions_start = contributed.len();
            let schemas = if let Some(abilities) = &execution.abilities {
                abilities.set_prefix(
                    self.provider
                        .loads_abilities_in_place()
                        .then(|| planner.profile().fingerprint()),
                    history_offset,
                    interaction_ready,
                );
                let (schemas, instructions) = abilities
                    .materialized(interaction_ready)
                    .map_err(harness_context_error)?;
                contributed.extend(instructions);
                schemas
            } else {
                self.registry.schemas_with_interaction(interaction_ready)
            };

            let instructions_end = contributed.len();
            let mut fragment_ids = std::collections::BTreeSet::new();
            if self.config.system_prompt.is_some() {
                fragment_ids.insert("system".to_owned());
            }
            fragment_ids.extend(schemas.iter().map(|schema| format!("tool:{}", schema.name)));
            fragment_ids
                .extend((history_offset..history.len()).map(|index| format!("history:{index}")));
            for fragment in &contributed {
                if !fragment_ids.insert(fragment.id.as_str().to_owned()) {
                    return Err(request_rejected(format!(
                        "duplicate context fragment id `{}`",
                        fragment.id
                    )));
                }
            }

            for contributor in self.harness.context() {
                let descriptor = contributor.descriptor();
                let component_state = execution
                    .extension_state
                    .lock()
                    .expect("session extension state poisoned")
                    .get(descriptor.id().as_str())
                    .cloned();
                let patch = await_harness_phase(
                    contributor.contribute(&ContextView {
                        session: emitter.session().clone(),
                        turn: turn_id.clone(),
                        history: history_view.clone(),
                        activation: revisions.activation.clone(),
                        state: component_state,
                    }),
                    cancel,
                    deadline,
                    self.clock.clone(),
                    "running context contributor",
                )
                .await
                .map_err(harness_context_error)?;
                for fragment in patch.fragments {
                    validate_contributed_fragment(&fragment)?;
                    if !fragment_ids.insert(fragment.id.as_str().to_owned()) {
                        return Err(request_rejected(format!(
                            "duplicate context fragment id `{}`",
                            fragment.id
                        )));
                    }
                    contributed.push(fragment);
                }
            }
            // Only a closed step can cross this boundary. Count the actual
            // candidate (including newly delivered messages) before trimming.
            if step > 0
                && let Some(flat) = flat_summary
            {
                let count = planner.summary_input(
                    self.config.system_prompt.as_deref(),
                    projected_history,
                    history_offset,
                    &schemas,
                    &contributed,
                    (projected_active_start < projected_history.len())
                        .then_some(projected_active_start),
                )?;
                if machine
                    .summarize_step(flat, history, active_history_start, count, step, deadline)
                    .await
                    .map_err(harness_context_error)?
                {
                    // Rebuild from the checkpoint, just as a cold resume does.
                    return Ok(None);
                }
            }
            let plan_request = |schemas: &[_], contributed: &[_]| {
                if internal_input.is_some() {
                    let active_suffix_start = (projected_active_start < projected_history.len())
                        .then_some(projected_active_start);
                    planner.plan_internal_turn_from(
                        self.config.system_prompt.as_deref(),
                        projected_history,
                        history_offset,
                        schemas,
                        contributed,
                        active_suffix_start,
                        &semantic_provenance,
                        &revisions,
                        &activation,
                    )
                } else if history_offset == 0 {
                    planner.plan_activated_turn_from(
                        self.config.system_prompt.as_deref(),
                        projected_history,
                        schemas,
                        contributed,
                        projected_active_start,
                        &revisions,
                        &activation,
                    )
                } else {
                    planner.plan_projected_turn_from(
                        self.config.system_prompt.as_deref(),
                        projected_history,
                        history_offset,
                        schemas,
                        contributed,
                        projected_active_start,
                        &semantic_provenance,
                        &revisions,
                        &activation,
                    )
                }
            };

            let mut planned = plan_request(&schemas, &contributed)?;
            let outcome = planned.plan.compaction_outcome();
            let compacted = !outcome.evicted.is_empty()
                || !outcome.bounded.is_empty()
                || outcome.summarized.len() > semantic_provenance.len();
            if let Some(abilities) = execution
                .abilities
                .as_ref()
                .filter(|abilities| compacted && abilities.fold_loaded(interaction_ready))
            {
                // The first pass has not committed a cache baseline or a
                // manifest. Replan the larger prefix against the same budget,
                // without rerunning contributors or publishing the draft.
                let (schemas, instructions) = abilities
                    .materialized(interaction_ready)
                    .map_err(harness_context_error)?;
                contributed.splice(instructions_start..instructions_end, instructions);
                planned = plan_request(&schemas, &contributed)?;
            }

            let plan = &planned.plan;
            #[cfg(feature = "lcm")]
            if let Some(lcm) = &self.history_lcm {
                let overhead = lcm.observe_plan(emitter.session(), plan.budget_report());
                if let Some(state) = execution
                    .extension_state
                    .lock()
                    .expect("session extension state poisoned")
                    .get_mut(crate::harness::LCM_COMPONENT_ID)
                {
                    state.value["fixed_overhead_tokens"] = serde_json::json!(overhead);
                }
            }
            emitter.emit(
                turn.clone(),
                RuntimeEvent::ContextPlanned {
                    context: plan.fingerprint(),
                    cache_plan: plan
                        .cache_plan()
                        .map(CachePlan::fingerprint)
                        .unwrap_or_else(|| plan.fingerprint()),
                    segment_count: plan.segments().len() as u32,
                    totals: segment_totals(plan),
                    input_tokens: plan.input_tokens(),
                    input_budget_tokens: plan.input_budget(),
                    reserved_tokens: plan
                        .output_reserve()
                        .saturating_add(plan.reasoning_reserve()),
                    confidence: map_confidence(plan.confidence()),
                    capability_overflow_tokens: plan.budget_report().capability_overflow_tokens,
                    images_text_only: plan.image_projection_report().text_only,
                    images_windowed: plan.image_projection_report().window,
                },
            );

            let compaction = plan.compaction_outcome();
            if execution.compaction_is_news(compaction) {
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::ContextCompacted {
                        context: plan.fingerprint(),
                        reason: CompactionReason::BudgetExceeded,
                        evicted: compaction
                            .evicted
                            .iter()
                            .map(|fragment| SegmentId::new(fragment.as_str()))
                            .collect(),
                        summaries: compaction
                            .summarized
                            .iter()
                            .map(|summary| {
                                SummaryCoverage::new(
                                    SegmentId::new(summary.summary.as_str()),
                                    summary
                                        .covers
                                        .iter()
                                        .map(|fragment| SegmentId::new(fragment.as_str()))
                                        .collect(),
                                )
                            })
                            .collect(),
                        reclaimed_tokens: compaction.reclaimed_tokens,
                    },
                );
            }

            if let Some(cache_plan) = plan.cache_plan() {
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::CachePlanChanged {
                        cache_plan: cache_plan.fingerprint(),
                        preserved_prefix_tokens: cache_plan.preserved_prefix_tokens,
                        invalidated_prefix_tokens: cache_plan.invalidated_tokens,
                        // The signal that matters for this event is prefix reuse:
                        // an implicit-prefix provider that cannot honor a stray
                        // ephemeral hint still reuses the stable prefix, and
                        // reporting it as unsupported hid exactly the caching it
                        // was doing. Unhonored classes remain observable through
                        // the plan manifest.
                        provider_cache_supported: cache_plan
                            .provider_cache
                            .capability
                            .supports_stable,
                        request_divergence: planner
                            .request_divergence(plan)
                            .map(project_request_divergence),
                        first_changed_fragment: cache_fragment_diagnostic(
                            cache_plan.first_changed_fragment().map(|id| id.as_str()),
                        ),
                    },
                );
            }

            let internal = internal_input.is_some();
            let mut turn_manifest = TurnManifest::new(turn_id.clone(), planned.manifest);
            if let Some(input) = internal_input {
                turn_manifest = turn_manifest.with_internal_source(input.source);
            }
            {
                let mut state = state.lock().expect("session state poisoned");
                let mut extensions = execution
                    .extension_state
                    .lock()
                    .expect("session extension state poisoned");
                let count = crate::runtime::manifests::planned_steps(
                    extensions.get(crate::runtime::manifests::MANIFEST_BOUNDARY_NAMESPACE),
                    state.manifests(),
                )
                .map_err(manifest_boundary_error)?
                .checked_add(1)
                .ok_or_else(|| RuntimeError::conflict("manifest planned-step counter overflow"))
                .map_err(manifest_boundary_error)?;
                extensions.insert(
                    crate::runtime::manifests::MANIFEST_BOUNDARY_NAMESPACE.to_owned(),
                    crate::runtime::manifests::boundary_record(count),
                );
                state.push_manifest(turn_manifest, self.manifest_window);
            }

            let mut request =
                crate::journal_profile_sync!("rt.runtime.provider_request_materialization", {
                    plan.to_provider_request(self.config.model.clone())
                });
            request.hosted_tools = self.config.hosted_tools.clone();
            request.sampling = self.config.sampling.clone();
            request.reasoning = self.config.reasoning.clone();
            request.structured_output = self.config.structured_output.clone();
            request.max_output_tokens = self.config.max_output_tokens;
            for interceptor in self.harness.model() {
                let descriptor = interceptor.descriptor();
                let component_state = execution
                    .extension_state
                    .lock()
                    .expect("session extension state poisoned")
                    .get(descriptor.id().as_str())
                    .cloned();
                let patch = await_harness_phase(
                    interceptor.before_model(&ModelView {
                        session: emitter.session().clone(),
                        turn: turn_id.clone(),
                        step,
                        internal,
                        activation: revisions.activation.clone(),
                        request: request.clone(),
                        state: component_state,
                    }),
                    cancel,
                    deadline,
                    self.clock.clone(),
                    "running model interceptor",
                )
                .await
                .map_err(harness_context_error)?;
                patch.apply(&mut request);
                match &request.tool_choice {
                    ToolChoice::Named(name)
                        if !request.tools.iter().any(|schema| &schema.name == name) =>
                    {
                        return Err(request_rejected(format!(
                            "model interceptor selected inactive tool `{name}`"
                        )));
                    }
                    ToolChoice::Required if request.tools.is_empty() => {
                        return Err(request_rejected(
                            "model interceptor requires a tool but the frozen activation has none",
                        ));
                    }
                    _ => {}
                }
            }
            let cache = plan.cache_plan().map(|cache_plan| ProviderCacheProjection {
                cache_plan: cache_plan.fingerprint(),
                cache_identity: cache_plan.cache_identity.clone(),
                expected_read_tokens: cache_plan.expected_read_tokens(),
                confidence: map_confidence(plan.confidence()),
                provider_cache_supported: cache_plan.provider_cache.capability.supports_stable,
            });
            let cache_plan = plan.cache_plan().cloned();
            Ok(Some(PlannedProviderRequest {
                plan: plan.clone(),
                request,
                cache,
                cache_plan,
            }))
        })
    }

    /// Validates the request against the model's capabilities. Unsupported
    /// features either fail before any network I/O or, when the host allows it,
    /// are downgraded with an emitted event.
    pub(super) fn validate_and_downgrade(
        &self,
        request: &mut ProviderRequest,
        emitter: &EventEmitter,
        turn: &Option<TurnId>,
    ) -> Result<(), ProviderError> {
        let caps = self.provider.capabilities(&request.model).ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::BadRequest,
                format!("no capabilities for model `{}`", request.model),
            )
        })?;

        for feature in caps.unsupported_for(request) {
            let allowed = match feature {
                UnsupportedFeature::Reasoning | UnsupportedFeature::ReasoningControls => {
                    self.config.downgrade.reasoning
                }
                UnsupportedFeature::Tools => self.config.downgrade.tools,
                UnsupportedFeature::StructuredOutput => self.config.downgrade.structured_output,
                UnsupportedFeature::Streaming | UnsupportedFeature::HostedWebSearch => false,
            };
            if !allowed {
                return Err(ProviderError::unsupported(&[feature]));
            }
            emitter.emit(
                turn.clone(),
                RuntimeEvent::Downgrade {
                    capability: feature.name().to_string(),
                    detail: "requested capability is unsupported by the model; downgraded".into(),
                },
            );
            match feature {
                UnsupportedFeature::Reasoning | UnsupportedFeature::ReasoningControls => {
                    request.reasoning = None;
                }
                UnsupportedFeature::Tools => {
                    request.tools.clear();
                    request.tool_choice = ToolChoice::None;
                }
                UnsupportedFeature::StructuredOutput => request.structured_output = None,
                UnsupportedFeature::Streaming | UnsupportedFeature::HostedWebSearch => {}
            }
        }
        Ok(())
    }

    /// Removes provider-cache projections after a permissive tool downgrade.
    /// The immutable context plan was compiled with the schemas present, so
    /// clearing the request's identity/boundary and the associated expected
    /// evidence is the safe fail-closed outcome when recomputing a plan is no
    /// longer possible at this boundary.
    pub(super) fn suppress_cache_after_tool_downgrade(
        planned_with_tools: bool,
        request: &mut ProviderRequest,
        cache: &mut Option<ProviderCacheProjection>,
        cache_plan: &mut Option<CachePlan>,
    ) {
        if planned_with_tools && request.tools.is_empty() {
            request.cache_identity = None;
            request.cache_boundary = None;
            *cache = None;
            *cache_plan = None;
        }
    }

    /// Runs a single provider request across its retry attempts, recording each
    /// attempt's usage and never hiding a failed attempt.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_provider(
        &self,
        mut request: ProviderRequest,
        request_id: &RequestId,
        mut cache: Option<&ProviderCacheProjection>,
        provider_plan: Option<(&RunPlanner, &ContextPlan)>,
        emitter: &EventEmitter,
        minter: &IdMinter,
        turn_cancel: &Cancellation,
        turn: &Option<TurnId>,
        turn_deadline: Deadline,
        has_next_route: bool,
        state: &Arc<Mutex<SessionState>>,
    ) -> ProviderTurnOutcome {
        use super::fallback::{FirstResponseBudget, wait_budget};
        use agent_runtime_core::event::ModelFallbackReason;
        let retry = self.config.retry;
        let mut offline_until = None;
        let fallback_enabled = !self.fallback_routes.is_empty();
        let mut startup = FirstResponseBudget::new(self.clock.as_ref(), None);
        let replay_safe = self.provider.pre_output_replay_safe(&request);
        let mut request_progress = false;
        let mut preparation_complete = false;
        let mut attempt_index: u32 = 0;
        let mut credential_recovery_used = false;
        let original_message_count = request.messages.len();
        let planner = provider_plan.map_or(
            self.route_planner
                .as_deref()
                .unwrap_or(self.planner_template.as_ref()),
            |(planner, _)| planner,
        );
        // The plan becomes a provider-cache predecessor only after an adapter
        // accepts the normalized request and returns a stream. Adapter-local
        // payload validation may fail synchronously before any provider I/O;
        // committing earlier would seed a false baseline for a request the
        // provider never received. Retries share this one-shot boundary.
        // Only a request built from a plan can calibrate that plan's sizer.
        let planned_request = provider_plan.is_some();
        let mut provider_plan = provider_plan;
        loop {
            if turn_cancel.is_cancelled() {
                return ProviderTurnOutcome::Cancelled;
            }
            if turn_deadline.is_expired(self.clock.as_ref()) {
                return ProviderTurnOutcome::LimitReached {
                    limit: LimitKind::Time,
                    provider_error_kind: None,
                };
            }
            let attempt_id = minter.attempt();
            let max_attempts = (attempt_index < retry.max_attempts).then_some(retry.max_attempts);
            emitter.emit(
                turn.clone(),
                RuntimeEvent::ProviderAttemptStarted {
                    request: request_id.clone(),
                    attempt: attempt_id.clone(),
                    index: attempt_index,
                    model: request.model.to_string(),
                },
            );

            let attempt_deadline = match self.config.attempt_time_limit_ms {
                Some(ms) => turn_deadline.earliest(Deadline::after(self.clock.as_ref(), ms)),
                None => turn_deadline,
            };
            let attempt_cancel = turn_cancel.child();
            let ctx = ProviderCallContext {
                // Stable for the life of the session, which is what a
                // provider-side prefix cache has to be partitioned by.
                session: emitter.session().clone(),
                request_id: request_id.clone(),
                attempt_id: attempt_id.clone(),
                cache_identity: cache.and_then(|projection| projection.cache_identity.clone()),
                purpose: ProviderAttemptPurpose::Ordinary,
                cancel: attempt_cancel.clone(),
                deadline: attempt_deadline,
            };

            let mut text = String::new();
            let mut attempt_visible_output = false;
            let mut accepted_semantic_event = false;
            let mut response_progress = false;
            let mut reasoning = ReasoningAccumulator::default();
            let mut usage = UsageDelta::new();
            let mut hosted_searches = 0u64;
            let mut cache_observation: Option<(Option<u64>, Option<u64>)> = None;
            let mut reached_cache_evidence_boundary = false;
            let mut assembler = ToolCallAssembler::default();
            let mut error: Option<ProviderError> = None;
            let mut provider_finish: Option<FinishReason> = None;
            let mut coalescer = DeltaCoalescer::new(
                self.config.delta_coalesce_bytes,
                self.config.delta_coalesce_window_ms,
            );
            // Turns a coalescer flush into the `RuntimeEvent`s it represents,
            // in order. A closure (not a free function) so it can borrow
            // `emitter`/`turn`/`request_id`/`attempt_id` from this attempt's
            // scope instead of threading them through every call site.
            let emit_coalesced = |deltas: Vec<CoalescedDelta>| {
                for delta in deltas {
                    match delta {
                        CoalescedDelta::Text(text) => emitter.emit(
                            turn.clone(),
                            RuntimeEvent::TextDelta {
                                request: request_id.clone(),
                                attempt: attempt_id.clone(),
                                text,
                            },
                        ),
                        CoalescedDelta::Reasoning { text, redacted } => emitter.emit(
                            turn.clone(),
                            RuntimeEvent::ReasoningDelta {
                                request: request_id.clone(),
                                attempt: attempt_id.clone(),
                                text,
                                redacted,
                            },
                        ),
                    }
                }
            };

            let mut startup_timeout = false;
            let mut stream_accepted = false;
            let prepared = if !preparation_complete {
                let prepared = tokio::select! {
                    biased;
                    _ = turn_cancel.cancelled() => Err(ProviderError::new(ProviderErrorKind::Cancelled, "cancelled")),
                    _ = wait_budget(turn_deadline.remaining_millis(self.clock.as_ref())) => {
                        attempt_cancel.cancel(CancelReason::Timeout);
                        Err(ProviderError::new(ProviderErrorKind::Timeout, "turn deadline elapsed during provider preparation"))
                    }
                    result = self.provider.prepare_request(&request, &ctx) => result,
                };
                if prepared.is_ok() {
                    preparation_complete = true;
                    startup = FirstResponseBudget::new(
                        self.clock.as_ref(),
                        self.first_response_timeout_ms,
                    );
                }
                prepared
            } else {
                Ok(())
            };
            let opened = if let Err(error) = prepared {
                Err(error)
            } else if !fallback_enabled {
                self.provider.stream(request.clone(), ctx).await
            } else {
                tokio::select! {
                    biased;
                    _ = turn_cancel.cancelled() => Err(ProviderError::new(ProviderErrorKind::Cancelled, "cancelled")),
                    _ = wait_budget(turn_deadline.remaining_millis(self.clock.as_ref())) => {
                        attempt_cancel.cancel(CancelReason::Timeout);
                        Err(ProviderError::new(ProviderErrorKind::Timeout, "turn deadline elapsed"))
                    }
                    _ = wait_budget(startup.remaining(self.clock.as_ref())) => {
                        startup_timeout = true;
                        attempt_cancel.cancel(CancelReason::Timeout);
                        Err(ProviderError::new(ProviderErrorKind::Timeout, "first-response timeout"))
                    }
                    result = self.provider.stream(request.clone(), ctx) => result,
                }
            };
            match opened {
                Err(perr) => error = Some(perr),
                Ok(mut stream) => {
                    stream_accepted = true;
                    if let Some((planner, plan)) = provider_plan.take() {
                        planner.commit_provider_plan(plan);
                    }
                    loop {
                        // Waiting only for the next stream event would let a
                        // provider that stalls mid-answer hold the pending
                        // tail invisible for as long as it stayed quiet. When
                        // a buffer is pending, wait at most the rest of its
                        // window: on expiry it flushes and the loop returns to
                        // an ordinary await. `Next` is cancel-safe, so a
                        // timed-out poll consumes nothing.
                        let next = tokio::select! {
                            biased;
                            _ = turn_cancel.cancelled(), if fallback_enabled => {
                                attempt_cancel.cancel(CancelReason::UserRequested);
                                error = Some(ProviderError::new(ProviderErrorKind::Cancelled, "cancelled"));
                                break;
                            }
                            _ = wait_budget(turn_deadline.remaining_millis(self.clock.as_ref())), if fallback_enabled => {
                                attempt_cancel.cancel(CancelReason::Timeout);
                                error = Some(ProviderError::new(ProviderErrorKind::Timeout, "turn deadline elapsed"));
                                break;
                            }
                            _ = wait_budget(startup.remaining(self.clock.as_ref())) => {
                                startup_timeout = true;
                                attempt_cancel.cancel(CancelReason::Timeout);
                                error = Some(ProviderError::new(ProviderErrorKind::Timeout, "first-response timeout"));
                                break;
                            }
                            _ = wait_budget(coalescer.pending_window_remaining_ms(self.clock.now())) => {
                                emit_coalesced(coalescer.drain());
                                continue;
                            }
                            next = stream.next() => next,
                        };
                        let Some(event) = next else { break };
                        if turn_cancel.is_cancelled() {
                            error = Some(ProviderError::new(
                                ProviderErrorKind::Cancelled,
                                "cancelled",
                            ));
                            break;
                        }
                        let meaningful = match &event {
                            ProviderStreamEvent::ResponseProgress => true,
                            ProviderStreamEvent::TextDelta { text } => !text.is_empty(),
                            ProviderStreamEvent::ReasoningDelta {
                                text, signature, ..
                            } => !text.is_empty() || signature.is_some(),
                            ProviderStreamEvent::ToolCallDelta {
                                id,
                                name,
                                arguments_fragment,
                                ..
                            } => id.is_some() || name.is_some() || !arguments_fragment.is_empty(),
                            ProviderStreamEvent::HostedSearch { .. } => true,
                            ProviderStreamEvent::Finish { reason } => {
                                matches!(reason, FinishReason::Stop | FinishReason::ToolCalls)
                            }
                            _ => false,
                        };
                        if meaningful {
                            request_progress = true;
                            startup.disarm();
                        }
                        match event {
                            ProviderStreamEvent::ResponseProgress => {
                                accepted_semantic_event = true;
                                response_progress = true;
                            }
                            ProviderStreamEvent::TextDelta { text: t } => {
                                accepted_semantic_event = true;
                                response_progress = true;
                                if !t.is_empty() {
                                    attempt_visible_output = true;
                                }
                                text.push_str(&t);
                                // Canonical accumulation above is unchanged;
                                // only the emitted `RuntimeEvent`s are
                                // coalesced. See `DeltaCoalescer`.
                                emit_coalesced(coalescer.push_text(&t, self.clock.now()));
                            }
                            ProviderStreamEvent::ReasoningDelta {
                                text: t,
                                redacted,
                                signature,
                            } => {
                                accepted_semantic_event = true;
                                response_progress = true;
                                reasoning.push(&t, redacted, signature);
                                // The signature is provider integrity data for
                                // canonical replay; the UI event stream never
                                // needs it.
                                emit_coalesced(coalescer.push_reasoning(
                                    &t,
                                    redacted,
                                    self.clock.now(),
                                ));
                            }
                            ProviderStreamEvent::ToolCallDelta {
                                index,
                                id,
                                name,
                                arguments_fragment,
                            } => {
                                accepted_semantic_event = true;
                                response_progress = true;
                                // A tool call is a content switch as much as
                                // text↔reasoning is. Without this, the prose
                                // that introduces a call ("let me read the
                                // file") stays pending for the whole argument
                                // stream. Draining an empty coalescer costs
                                // nothing, so a call's later fragments pay no
                                // price for it.
                                emit_coalesced(coalescer.drain());
                                assembler.push(index, id, name, &arguments_fragment);
                            }
                            ProviderStreamEvent::HostedSearch {
                                action,
                                query,
                                sources,
                            } => {
                                accepted_semantic_event = true;
                                response_progress = true;
                                hosted_searches = hosted_searches.saturating_add(1);
                                emit_coalesced(coalescer.drain());
                                let history_index = state
                                    .lock()
                                    .expect("session state poisoned")
                                    .history()
                                    .len();
                                emitter.emit_retained(
                                    turn.clone(),
                                    RuntimeEvent::HostedSearch {
                                        action,
                                        query,
                                        sources,
                                    },
                                    history_index,
                                );
                            }
                            ProviderStreamEvent::Usage { delta } => {
                                accepted_semantic_event = true;
                                response_progress = true;
                                reached_cache_evidence_boundary = true;
                                usage.merge(&delta);
                            }
                            ProviderStreamEvent::CacheObservation {
                                read_tokens,
                                write_tokens,
                            } => {
                                if read_tokens.is_none() && write_tokens.is_none() {
                                    // A manually-constructed empty event is
                                    // not evidence. Adapters are expected to
                                    // use `ProviderStreamEvent::cache_observation`,
                                    // which rejects this shape at creation.
                                    continue;
                                }
                                accepted_semantic_event = true;
                                response_progress = true;
                                reached_cache_evidence_boundary = true;
                                // A pending coalesced delta must land before
                                // this non-delta event so emission order
                                // matches stream arrival order. Cache values
                                // themselves are held until the attempt's
                                // final usage boundary so duplicate provider
                                // frames cannot create duplicate evidence.
                                emit_coalesced(coalescer.drain());
                                match &mut cache_observation {
                                    Some((observed_read, observed_write)) => {
                                        if read_tokens.is_some() {
                                            *observed_read = read_tokens;
                                        }
                                        if write_tokens.is_some() {
                                            *observed_write = write_tokens;
                                        }
                                    }
                                    None => {
                                        cache_observation = Some((read_tokens, write_tokens));
                                    }
                                }
                            }
                            ProviderStreamEvent::Downgrade { capability, detail } => {
                                accepted_semantic_event = true;
                                emit_coalesced(coalescer.drain());
                                emitter.emit(
                                    turn.clone(),
                                    RuntimeEvent::Downgrade { capability, detail },
                                );
                            }
                            ProviderStreamEvent::RateLimit { snapshot } => {
                                // Server-reported limit metadata, not model
                                // output: surfaced to observers without
                                // counting as semantic progress.
                                emit_coalesced(coalescer.drain());
                                emitter.emit(
                                    turn.clone(),
                                    RuntimeEvent::RateLimitObservation {
                                        attempt: attempt_id.clone(),
                                        snapshot,
                                    },
                                );
                            }
                            ProviderStreamEvent::VendorMetadata { .. } => {}
                            ProviderStreamEvent::Finish { reason } => {
                                accepted_semantic_event = true;
                                response_progress = true;
                                reached_cache_evidence_boundary = true;
                                provider_finish = Some(reason);
                                break;
                            }
                            ProviderStreamEvent::Error { error: e } => {
                                error = Some(e);
                                break;
                            }
                        }
                    }
                }
            }
            // A provider is allowed to close a successful stream without an
            // explicit Finish frame. Content deltas still prove that a
            // response reached the runtime, so omission of cache fields must
            // resolve to `unknown`; a transport error or cancellation before
            // any response progress remains state-free.
            if error.is_none() && response_progress {
                reached_cache_evidence_boundary = true;
            }
            // Every stream exit path — natural end, `Finish`, `Error`, or the
            // `turn_cancel.is_cancelled()` break above — falls through to
            // here, so one flush covers all of them: pending text is never
            // silently dropped on any exit.
            emit_coalesced(coalescer.drain());

            if hosted_searches > 0
                && !usage.iter().any(|(kind, _)| {
                    kind == agent_runtime_core::usage::CounterKind::WebSearchRequests
                })
            {
                usage.add(
                    agent_runtime_core::usage::CounterKind::WebSearchRequests,
                    hosted_searches,
                );
            }
            let mut tool_calls = Vec::new();
            let mut correction = None;
            // Filtered, errored and cancelled output is never correctable.
            // Length-truncated arguments can be retried as smaller calls;
            // an exhausted correction still reports the output limit.
            let terminal_finish = provider_finish.is_some_and(|finish| {
                !matches!(
                    finish,
                    FinishReason::Stop | FinishReason::ToolCalls | FinishReason::Length
                )
            });
            if error.is_none()
                && provider_finish == Some(FinishReason::Stop)
                && !assembler.is_empty()
            {
                error = Some(ProviderError::new(
                    ProviderErrorKind::MalformedStream,
                    "provider finish reason did not match its streamed tool calls",
                ));
            }
            if error.is_none() && !terminal_finish {
                match assembler.finish_with_correction(minter) {
                    Ok(calls) => {
                        if provider_finish == Some(FinishReason::Length) {
                            // No call from an output-limited response executes.
                            tool_calls = calls;
                        } else if let Some(validation_error) = calls
                            .iter()
                            .find_map(|call| self.registry.validate_call(call).err())
                        {
                            error = Some(validation_error);
                        } else {
                            tool_calls = calls;
                        }
                    }
                    Err(assembly_error) => {
                        correction = assembly_error.correction;
                        if correction.is_some() || provider_finish != Some(FinishReason::Length) {
                            error = Some(assembly_error.error);
                        }
                    }
                }
            }

            let finish = provider_finish.unwrap_or({
                if tool_calls.is_empty() {
                    FinishReason::Stop
                } else {
                    FinishReason::ToolCalls
                }
            });
            if error.is_none()
                && ((finish == FinishReason::Stop && !tool_calls.is_empty())
                    || (finish == FinishReason::ToolCalls && tool_calls.is_empty()))
            {
                error = Some(ProviderError::new(
                    ProviderErrorKind::MalformedStream,
                    "provider finish reason did not match its streamed tool calls",
                ));
            }

            let failed = error.is_some()
                || matches!(
                    finish,
                    FinishReason::Length
                        | FinishReason::ContentFilter
                        | FinishReason::Error
                        | FinishReason::Cancelled
                );
            if !usage.is_empty() || fallback_enabled {
                let record = UsageRecord {
                    source: UsageSource::ProviderAttempt,
                    provenance: Provenance {
                        summary: None,
                        request: Some(request_id.clone()),
                        attempt: Some(attempt_id.clone()),
                        tool_call: None,
                        purpose: None,
                        attempt_purpose: Some(ProviderAttemptPurpose::Ordinary),
                        cache_identity: cache
                            .and_then(|projection| projection.cache_identity.clone()),
                        failed,
                    },
                    delta: usage.clone(),
                };
                state
                    .lock()
                    .expect("session state poisoned")
                    .record_usage(record.clone());
                emitter.emit(turn.clone(), RuntimeEvent::Usage { record });
            }
            let reported_input = {
                use agent_runtime_core::usage::CounterKind;
                usage
                    .get(CounterKind::InputUncached)
                    .saturating_add(usage.get(CounterKind::InputCached))
                    .saturating_add(usage.get(CounterKind::CacheWrite))
            };
            if planned_request
                && reported_input > 0
                && request.messages.len() == original_message_count
                && request.model == planner.profile().model
            {
                planner.observe_provider_input(reported_input);
            }

            let cache_contract = self
                .provider
                .capabilities(&request.model)
                .map(|capabilities| capabilities.cache_contract())
                .unwrap_or_default();
            let cache_expired = error
                .as_ref()
                .is_some_and(|error| error.kind == ProviderErrorKind::CacheExpired);
            let cache_expiry_supported =
                cache_expired && cache_contract.evidence.cache_scoped_errors;

            if let Some((read_tokens, write_tokens)) = cache_observation {
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::CacheObservation {
                        request: Some(request_id.clone()),
                        attempt: Some(attempt_id.clone()),
                        cache_plan: cache.map(|projection| projection.cache_plan.clone()),
                        cache_identity: cache
                            .and_then(|projection| projection.cache_identity.clone()),
                        read_tokens,
                        write_tokens,
                    },
                );
                if let Some(identity) = cache
                    .and_then(|projection| projection.cache_identity.clone())
                    .filter(|_| cache_contract.evidence.stream)
                {
                    let mut evidence = CacheAvailabilityEvidence::stream(
                        identity,
                        request_id.clone(),
                        attempt_id.clone(),
                        0,
                        read_tokens,
                        write_tokens,
                    );
                    let miss_observed = cache
                        .and_then(|projection| projection.expected_read_tokens)
                        .zip(read_tokens)
                        .is_some_and(|(expected, observed)| observed < expected);
                    if miss_observed {
                        evidence = evidence.with_kind(CacheEvidenceKind::Miss);
                    }
                    if !miss_observed
                        && let Some(cause) =
                            correlated_refresh_cause(&cache_contract, read_tokens, write_tokens)
                    {
                        evidence = evidence.with_contract_refresh(
                            &cache_contract,
                            self.clock.now(),
                            cause,
                        );
                    }
                    // Do not promote an adapter-local malformed observation
                    // into canonical evidence or an event. Raw observation
                    // remains available for diagnostics above.
                    if evidence.validate().is_ok()
                        && self
                            .cache
                            .record_evidence(emitter.session(), evidence.clone())
                            .is_ok()
                    {
                        emitter.emit(
                            turn.clone(),
                            RuntimeEvent::CacheAvailabilityEvidenceRecorded { evidence },
                        );
                    }
                }
            }

            if cache_expiry_supported
                && let Some(identity) =
                    cache.and_then(|projection| projection.cache_identity.clone())
            {
                let evidence = CacheAvailabilityEvidence::cache_scoped_expiry(
                    identity.clone(),
                    Some(request_id.clone()),
                    Some(attempt_id.clone()),
                    None,
                    u32::from(cache_observation.is_some()),
                );
                if self
                    .cache
                    .record_evidence(emitter.session(), evidence.clone())
                    .is_ok()
                {
                    emitter.emit(
                        turn.clone(),
                        RuntimeEvent::CacheAvailabilityEvidenceRecorded { evidence },
                    );
                    emitter.emit(
                        turn.clone(),
                        RuntimeEvent::CacheStateChanged {
                            request: request_id.clone(),
                            attempt: attempt_id.clone(),
                            cache_plan: cache
                                .map(|projection| projection.cache_plan.clone())
                                .unwrap_or_else(|| Fingerprint::of_fields(["no-cache-plan"])),
                            cache_identity: Some(identity),
                            state: CacheState::Expired,
                            expected_read_tokens: cache
                                .and_then(|projection| projection.expected_read_tokens),
                            observed_read_tokens: cache_observation
                                .and_then(|observation| observation.0),
                            observed_write_tokens: cache_observation
                                .and_then(|observation| observation.1),
                            missed_tokens: None,
                            confidence: cache
                                .map(|projection| projection.confidence)
                                .unwrap_or(EstimationConfidence::Estimated),
                        },
                    );
                }
            }

            if reached_cache_evidence_boundary
                && !cache_expiry_supported
                && let Some(projection) = cache
            {
                let (
                    state,
                    expected_read_tokens,
                    observed_read_tokens,
                    observed_write_tokens,
                    missed_tokens,
                ) = resolve_cache_state(
                    projection,
                    cache_observation,
                    cache_contract.evidence.stream,
                );
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::CacheStateChanged {
                        request: request_id.clone(),
                        attempt: attempt_id.clone(),
                        cache_plan: projection.cache_plan.clone(),
                        cache_identity: projection.cache_identity.clone(),
                        state,
                        expected_read_tokens,
                        observed_read_tokens,
                        observed_write_tokens,
                        missed_tokens,
                        confidence: projection.confidence,
                    },
                );
            }

            if turn_cancel.is_cancelled() {
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::ProviderAttemptOutputDiscarded {
                        request: request_id.clone(),
                        attempt: attempt_id.clone(),
                    },
                );
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::ProviderAttemptFinished {
                        attempt: attempt_id,
                        index: Some(attempt_index),
                        max_attempts,
                        finish: FinishReason::Cancelled,
                        retryable: false,
                        error: None,
                        retry_delay_ms: None,
                    },
                );
                return ProviderTurnOutcome::Cancelled;
            }

            if let Some(mut perr) = error {
                let mut correction_request = correction.map(|feedback| {
                    let mut corrected = request.clone();
                    corrected.messages.truncate(original_message_count);
                    corrected.messages.push(Message::user(feedback));
                    corrected.cache_identity = None;
                    corrected.cache_boundary = None;
                    corrected
                });
                let correction_over_budget = correction_request
                    .as_ref()
                    .map(|corrected| planner.correction_budget(corrected))
                    .filter(|(requested, limit)| requested > limit);
                let argument_correction = correction_request.is_some();
                let credential_recovery = !credential_recovery_used
                    && !accepted_semantic_event
                    && perr.credential_recovery
                        == Some(ProviderCredentialRecovery::RetryWithRenewedCredential);
                // Authentication failures are retryable only through the
                // exact-revision credential recovery contract. This prevents
                // an adapter from turning static or post-output auth failures
                // into ordinary retry loops.
                let ordinary_retryable =
                    perr.kind != ProviderErrorKind::Auth && is_retryable(&perr);
                let retryable = credential_recovery
                    || ordinary_retryable
                    || (argument_correction && correction_over_budget.is_none());
                let retry_budget_available = retry.allows_retry(attempt_index);
                // Start the window at the first failed connection, not at
                // budget exhaustion. Only the current failure can authorize
                // another probe; never replenish the ordinary budget.
                let offline_retry = if retry.offline_wait_ms > 0
                    && retry.max_backoff_ms > 0
                    && !has_next_route
                    && !request_progress
                    && !response_progress
                    && is_unreachable(&perr)
                {
                    let until = *offline_until.get_or_insert_with(|| {
                        Deadline::after(self.clock.as_ref(), retry.offline_wait_ms)
                    });
                    (!retry_budget_available && attempt_index < u32::MAX).then_some(until)
                } else {
                    None
                };
                let retry_deadline =
                    offline_retry.map_or(turn_deadline, |until| turn_deadline.earliest(until));
                let remaining_before_retry = retry_deadline.remaining_millis(self.clock.as_ref());
                let mut wait_ms = if argument_correction {
                    (retry_budget_available
                        && correction_over_budget.is_none()
                        && remaining_before_retry.is_none_or(|remaining| remaining > 0))
                    .then_some(0)
                } else if credential_recovery && retry_budget_available {
                    // Credential renewal already had an immediate replay
                    // contract before retry metadata existed. Keep that
                    // behavior unchanged and report the admitted zero delay.
                    Some(0)
                } else if ordinary_retryable && retry_budget_available {
                    Some(retry.backoff_ms(attempt_index, &perr))
                } else {
                    let extra = attempt_index
                        .saturating_add(1)
                        .saturating_sub(retry.max_attempts);
                    offline_retry.map(|_| retry.offline_backoff_ms(extra))
                };
                if let (Some(delay), Some(remaining)) =
                    (wait_ms, startup.remaining(self.clock.as_ref()))
                    && delay >= remaining
                    && remaining_before_retry.is_none_or(|ms| remaining < ms)
                {
                    wait_ms = None;
                    tokio::select! {
                        biased;
                        _ = turn_cancel.cancelled() => {}
                        _ = wait_budget(retry_deadline.remaining_millis(self.clock.as_ref())) => {}
                        _ = wait_budget(Some(remaining)) => { startup_timeout = true; }
                    }
                    if startup_timeout {
                        perr = ProviderError::new(
                            ProviderErrorKind::Timeout,
                            "first-response timeout during retry backoff",
                        );
                    }
                }
                if startup_timeout {
                    wait_ms = None;
                }
                // A final, partial interval waits out the earlier deadline
                // but does not admit or announce a retry at the boundary.
                let retry_delay_ms = wait_ms.filter(|delay| {
                    remaining_before_retry.is_none_or(|remaining| remaining > *delay)
                });
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::ProviderAttemptOutputDiscarded {
                        request: request_id.clone(),
                        attempt: attempt_id.clone(),
                    },
                );
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::ProviderAttemptFinished {
                        attempt: attempt_id,
                        index: Some(attempt_index),
                        // Omit the denominator starting with the decision
                        // that admits the first time-bounded extra attempt.
                        max_attempts: if offline_retry.is_some() && retry_delay_ms.is_some() {
                            None
                        } else {
                            max_attempts
                        },
                        finish: if argument_correction && finish == FinishReason::Length {
                            FinishReason::Length
                        } else {
                            FinishReason::Error
                        },
                        retryable,
                        error: Some(perr.clone()),
                        retry_delay_ms,
                    },
                );
                if perr.kind == ProviderErrorKind::Cancelled {
                    return ProviderTurnOutcome::Cancelled;
                }
                if turn_cancel.is_cancelled() {
                    return ProviderTurnOutcome::Cancelled;
                }
                // Wait after reporting the decision. Recheck deadlines at
                // wake-up too: scheduling or a clock jump can spend the
                // remaining budget while a shorter backoff is in progress.
                let mut deadline_elapsed = remaining_before_retry == Some(0);
                if !deadline_elapsed && wait_ms.is_some_and(|ms| ms > 0) {
                    tokio::select! {
                        biased;
                        _ = turn_cancel.cancelled() => return ProviderTurnOutcome::Cancelled,
                        _ = wait_budget(retry_deadline.remaining_millis(self.clock.as_ref())) => {
                            deadline_elapsed = true;
                        }
                        _ = wait_budget(startup.remaining(self.clock.as_ref())) => {
                            startup_timeout = true;
                        }
                        _ = wait_budget(retry_delay_ms) => {}
                    }
                    if startup_timeout || startup.remaining(self.clock.as_ref()) == Some(0) {
                        startup_timeout = true;
                        perr = ProviderError::new(
                            ProviderErrorKind::Timeout,
                            "first-response timeout during retry backoff",
                        );
                    }
                }
                if (deadline_elapsed && retry_deadline == turn_deadline)
                    || turn_deadline.is_expired(self.clock.as_ref())
                {
                    return ProviderTurnOutcome::LimitReached {
                        limit: LimitKind::Time,
                        provider_error_kind: None,
                    };
                }
                let safe_to_advance = fallback_enabled
                    && !request_progress
                    && (replay_safe || (!stream_accepted && request.hosted_tools.is_empty()));
                if startup_timeout {
                    if safe_to_advance {
                        return ProviderTurnOutcome::Fallback {
                            error: perr,
                            reason: ModelFallbackReason::FirstResponseTimeout,
                            elapsed_ms: startup.elapsed(self.clock.as_ref()),
                        };
                    }
                    return ProviderTurnOutcome::Failed(perr);
                }
                if retry_delay_ms.is_some()
                    && !deadline_elapsed
                    && !offline_retry.is_some_and(|until| until.is_expired(self.clock.as_ref()))
                {
                    if let Some(corrected) = correction_request.take() {
                        request = corrected;
                        cache = None;
                        provider_plan = None;
                        planner.retire_cache_baseline();
                    }
                    if credential_recovery {
                        credential_recovery_used = true;
                    }
                    attempt_index += 1;
                    continue;
                }
                if let Some((requested, limit)) = correction_over_budget {
                    return ProviderTurnOutcome::InputBudgetExceeded { requested, limit };
                }
                if argument_correction && turn_deadline.is_expired(self.clock.as_ref()) {
                    return ProviderTurnOutcome::LimitReached {
                        limit: LimitKind::Time,
                        provider_error_kind: None,
                    };
                }
                if argument_correction && finish == FinishReason::Length {
                    return ProviderTurnOutcome::LimitReached {
                        limit: LimitKind::Output,
                        provider_error_kind: None,
                    };
                }
                let reason = match perr.kind {
                    ProviderErrorKind::Auth if has_next_route => {
                        Some(ModelFallbackReason::CredentialRejected)
                    }
                    ProviderErrorKind::Unavailable => Some(ModelFallbackReason::Unavailable),
                    ProviderErrorKind::LimitExhausted => Some(ModelFallbackReason::QuotaExhausted),
                    ProviderErrorKind::Network
                    | ProviderErrorKind::Timeout
                    | ProviderErrorKind::Server
                    | ProviderErrorKind::RateLimited => Some(ModelFallbackReason::TransientFailure),
                    _ => None,
                };
                if let Some(reason) = reason.filter(|_| safe_to_advance) {
                    return ProviderTurnOutcome::Fallback {
                        error: perr,
                        reason,
                        elapsed_ms: startup.elapsed(self.clock.as_ref()),
                    };
                }
                if retryable {
                    return ProviderTurnOutcome::LimitReached {
                        limit: LimitKind::ProviderAttempts,
                        provider_error_kind: Some(perr.kind),
                    };
                }
                return ProviderTurnOutcome::Failed(perr);
            }

            // A terminal finish reason decides whether speculative output is
            // canonical before any commit event or history mutation occurs.
            // An output-limit response is not a completed answer and may also
            // contain an incomplete tool call, so its text and reasoning are
            // discarded just like filtered, cancelled, and errored output.
            let terminal_failure = match finish {
                FinishReason::Length => Some(ProviderTurnOutcome::LimitReached {
                    limit: LimitKind::Output,
                    provider_error_kind: None,
                }),
                FinishReason::Cancelled => Some(ProviderTurnOutcome::Cancelled),
                FinishReason::Error => Some(ProviderTurnOutcome::Failed(ProviderError::new(
                    ProviderErrorKind::MalformedStream,
                    "provider finished with an error but supplied no error event",
                ))),
                FinishReason::ContentFilter => {
                    Some(ProviderTurnOutcome::Failed(ProviderError::new(
                        ProviderErrorKind::BadRequest,
                        "provider filtered the response",
                    )))
                }
                FinishReason::Stop | FinishReason::ToolCalls => None,
            };
            if let Some(outcome) = terminal_failure {
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::ProviderAttemptOutputDiscarded {
                        request: request_id.clone(),
                        attempt: attempt_id.clone(),
                    },
                );
                emitter.emit(
                    turn.clone(),
                    RuntimeEvent::ProviderAttemptFinished {
                        attempt: attempt_id,
                        index: Some(attempt_index),
                        max_attempts,
                        finish,
                        retryable: false,
                        error: None,
                        retry_delay_ms: None,
                    },
                );
                return outcome;
            }

            return ProviderTurnOutcome::Success {
                attempt: attempt_id,
                attempt_index,
                max_attempts,
                attempt_visible_output,
                text,
                reasoning: reasoning.into_parts(),
                tool_calls,
                finish,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cache_fragment_diagnostic_omits_unsafe_ids_without_truncation() {
        for id in [
            "",
            "host secret text",
            "id\nsecret",
            "id\0secret",
            "id/secret",
            "é",
            &"x".repeat(257),
        ] {
            let report = project_request_divergence(agent_runtime_core::event::RequestDivergence {
                change_kind: agent_runtime_core::event::RequestChangeKind::Changed,
                shared_prefix_segments: 2,
                shared_prefix_tokens: 10,
                previous_segment_count: 3,
                previous_fragment_kind: Some("tool_result".into()),
                previous_fragment_id: Some(id.into()),
                current_fragment_kind: Some("tool_result".into()),
                current_fragment_id: Some(id.into()),
            });
            assert!(report.previous_fragment_id.is_none());
            assert!(report.current_fragment_id.is_none());
            assert_eq!(
                report.previous_fragment_kind.as_deref(),
                Some("tool_result")
            );
            assert_eq!(report.current_fragment_kind.as_deref(), Some("tool_result"));
            assert_eq!(report.shared_prefix_tokens, 10);
            let event = RuntimeEvent::CachePlanChanged {
                cache_plan: Fingerprint::of("plan"),
                preserved_prefix_tokens: 0,
                invalidated_prefix_tokens: 1,
                provider_cache_supported: true,
                first_changed_fragment: cache_fragment_diagnostic(Some(id)),
                request_divergence: Some(report),
            };
            let encoded = serde_json::to_value(event).unwrap();
            assert!(encoded.get("first_changed_fragment").is_none());
        }
        assert_eq!(cache_fragment_diagnostic(None), None);
        assert_eq!(
            cache_fragment_diagnostic(Some(&"x".repeat(256))),
            Some("x".repeat(256))
        );
        assert_eq!(
            cache_fragment_diagnostic(Some("instruction:host._-123")),
            Some("instruction:host._-123".into())
        );
    }
    use super::*;

    #[tokio::test]
    async fn hosted_tools_reaches_every_main_agent_request() {
        use agent_runtime_core::catalog::{ModelLimits, ResolvedModelProfile};
        use agent_runtime_core::provider::{Capabilities, HostedTool, ModelId};

        use crate::provider::fake::{FakeProvider, ScriptedStream};
        use crate::runtime::{RuntimeBuilder, StartSession};

        let tools = vec![HostedTool::WebSearch { max_uses: Some(5) }];
        let reply = ScriptedStream::new(vec![
            ProviderStreamEvent::TextDelta {
                text: "done".into(),
            },
            ProviderStreamEvent::Finish {
                reason: FinishReason::Stop,
            },
        ]);
        let provider = Arc::new(FakeProvider::new(
            "fake",
            Capabilities {
                hosted_web_search: true,
                ..Capabilities::basic_streaming()
            },
            vec![reply.clone(), reply],
        ));
        let runtime = RuntimeBuilder::new(ModelId::new("fake"))
            .provider(provider.clone())
            .model_profile(ResolvedModelProfile::explicit(
                "fake",
                ModelId::new("fake"),
                ModelLimits::new(128_000, 128_000, 4_096),
            ))
            .hosted_tools(tools.clone())
            .build()
            .unwrap();
        let session = runtime.start_session(StartSession::new()).await.unwrap();
        session.run(UserInput::text("search")).await.unwrap();
        session.run(UserInput::text("search again")).await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.hosted_tools == tools));
    }

    #[tokio::test]
    async fn hosted_tools_unsupported_fails_before_io_even_with_permissive_downgrades() {
        use agent_runtime_core::catalog::{ModelLimits, ResolvedModelProfile};
        use agent_runtime_core::provider::{HostedTool, ModelId};

        use crate::agent::config::DowngradePolicy;
        use crate::provider::fake::FakeProvider;
        use crate::runtime::{RuntimeBuilder, StartSession};

        let provider = Arc::new(FakeProvider::text_reply("must not run"));
        let runtime = RuntimeBuilder::new(ModelId::new("fake"))
            .provider(provider.clone())
            .model_profile(ResolvedModelProfile::explicit(
                "fake",
                ModelId::new("fake"),
                ModelLimits::new(128_000, 128_000, 4_096),
            ))
            .hosted_tools(vec![HostedTool::WebSearch { max_uses: None }])
            .downgrade_policy(DowngradePolicy::permissive())
            .build()
            .unwrap();
        let session = runtime.start_session(StartSession::new()).await.unwrap();
        let mut events = session.subscribe();
        session.run(UserInput::text("search")).await.unwrap();

        let mut errors = Vec::new();
        let mut finish = None;
        while let Some(envelope) = events.next().await {
            match envelope.payload {
                RuntimeEvent::Error { error } => errors.push(error),
                RuntimeEvent::Downgrade { .. } | RuntimeEvent::ProviderAttemptStarted { .. } => {
                    panic!("hosted search must fail before downgrade or provider I/O");
                }
                RuntimeEvent::TurnCompleted {
                    finish: completed, ..
                } => {
                    finish = Some(completed);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(finish, Some(TurnFinish::Failed));
        assert_eq!(
            errors,
            vec![
                RuntimeError::from(ProviderError::unsupported(&[
                    UnsupportedFeature::HostedWebSearch,
                ]))
                .with_failure_stage(agent_runtime_core::error::FailureStage::PreProvider)
            ]
        );
        assert!(provider.requests().is_empty());
    }

    #[tokio::test]
    async fn text_only_history_image_emits_context_planned_projection_count() {
        use agent_runtime_core::catalog::{Modality, ModelLimits, ResolvedModelProfile};
        use agent_runtime_core::provider::ModelId;

        use crate::provider::fake::FakeProvider;
        use crate::runtime::{RuntimeBuilder, StartSession};

        let provider = Arc::new(FakeProvider::text_reply("done"));
        let mut profile = ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(128_000, 128_000, 4_096),
        );
        profile.input_modalities = vec![Modality::Text];
        let runtime = RuntimeBuilder::new(ModelId::new("fake"))
            .provider(provider.clone())
            .model_profile(profile)
            .build()
            .expect("runtime builds");
        let session = runtime
            .start_session(StartSession::new().with_history(vec![
                Message {
                    role: Role::User,
                    content: vec![ContentPart::Image {
                        url: "data:image/png;base64,aW1hZ2U=".into(),
                        detail: None,
                    }],
                },
                Message::text(Role::Assistant, "image received"),
            ]))
            .await
            .expect("session starts");
        let mut events = session.subscribe();
        session
            .run(UserInput::text("continue"))
            .await
            .expect("turn completes");

        let mut counts = Vec::new();
        while let Some(envelope) = events.next().await {
            match envelope.payload {
                RuntimeEvent::ContextPlanned {
                    images_text_only,
                    images_windowed,
                    ..
                } => counts.push((images_text_only, images_windowed)),
                RuntimeEvent::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(counts, [(1, 0)]);
        let requests = provider.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].messages.iter().all(|message| {
            message
                .content
                .iter()
                .all(|part| !matches!(part, ContentPart::Image { .. }))
        }));
    }

    fn projection(expected_read_tokens: Option<u64>) -> ProviderCacheProjection {
        ProviderCacheProjection {
            cache_plan: Fingerprint::of("plan"),
            cache_identity: None,
            expected_read_tokens,
            confidence: EstimationConfidence::Exact,
            provider_cache_supported: true,
        }
    }

    #[test]
    fn explicit_zero_against_a_comparable_expectation_is_a_miss() {
        let resolved = resolve_cache_state(&projection(Some(105_000)), Some((Some(0), None)), true);
        assert_eq!(resolved.0, CacheState::MissObserved);
        assert_eq!(resolved.1, Some(105_000));
        assert_eq!(resolved.2, Some(0));
        assert_eq!(resolved.4, Some(105_000));
    }

    #[test]
    fn partial_read_uses_saturating_miss_arithmetic() {
        let resolved =
            resolve_cache_state(&projection(Some(105_000)), Some((Some(80_000), None)), true);
        assert_eq!(resolved.0, CacheState::MissObserved);
        assert_eq!(resolved.2, Some(80_000));
        assert_eq!(resolved.4, Some(25_000));
    }

    #[test]
    fn larger_than_expected_read_is_warm_with_derived_zero() {
        let resolved = resolve_cache_state(&projection(Some(10)), Some((Some(20), None)), true);
        assert_eq!(resolved.0, CacheState::WarmObserved);
        assert_eq!(resolved.4, Some(0));
    }

    #[test]
    fn first_request_zero_is_eligible_without_a_miss() {
        let resolved = resolve_cache_state(&projection(None), Some((Some(0), None)), true);
        assert_eq!(resolved.0, CacheState::Eligible);
        assert_eq!(resolved.4, None);
    }

    #[test]
    fn explicit_zero_with_a_zero_expectation_retains_derived_zero() {
        let resolved = resolve_cache_state(&projection(Some(0)), Some((Some(0), None)), true);
        assert_eq!(resolved.0, CacheState::Eligible);
        assert_eq!(resolved.4, Some(0));
    }

    #[test]
    fn omitted_cache_evidence_is_unknown() {
        let resolved = resolve_cache_state(&projection(Some(105_000)), None, true);
        assert_eq!(resolved.0, CacheState::Unknown);
        assert_eq!(resolved.1, Some(105_000));
        assert_eq!(resolved.2, None);
        assert_eq!(resolved.4, None);
    }

    #[test]
    fn unsupported_cache_plans_and_reporting_are_not_misses() {
        let mut unsupported = projection(Some(100));
        unsupported.provider_cache_supported = false;
        assert_eq!(
            resolve_cache_state(&unsupported, Some((Some(0), None)), true).0,
            CacheState::Unsupported
        );
        assert_eq!(
            resolve_cache_state(&projection(Some(100)), Some((Some(0), None)), false).0,
            CacheState::Unknown
        );
    }

    #[test]
    fn tool_downgrade_clears_cache_identity_boundary_and_evidence_projection() {
        let mut request = ProviderRequest::new(
            agent_runtime_core::provider::ModelId::new("model"),
            Vec::new(),
        );
        request
            .tools
            .push(agent_runtime_core::provider::ToolSchema {
                name: "read".into(),
                description: "read a file".into(),
                input_schema: serde_json::json!({"type": "object"}),
            });
        request.cache_identity = Some(CacheIdentity::legacy(
            Fingerprint::of("profile"),
            "provider",
            agent_runtime_core::provider::ModelId::new("model"),
            std::iter::empty(),
            agent_runtime_core::provider::PromptCacheControl::Implicit,
        ));
        request.cache_boundary = Some(agent_runtime_core::provider::ProviderCacheBoundary::new(
            0, 1, 0,
        ));
        request.tools.clear();
        request.tool_choice = ToolChoice::None;
        let mut cache = Some(projection(Some(100)));
        let mut cache_plan = None;

        Driver::suppress_cache_after_tool_downgrade(
            true,
            &mut request,
            &mut cache,
            &mut cache_plan,
        );

        assert!(request.cache_identity.is_none());
        assert!(request.cache_boundary.is_none());
        assert!(cache.is_none());
        assert!(cache_plan.is_none());
    }
}
