//! Neutral rendering of runtime events to a compact human log line.
//!
//! The presentation here is deliberately terse and product-neutral: it names
//! the canonical [`RuntimeEvent`] payload and summarizes its salient fields.
//! Consumers wanting a different look implement their own [`crate::EventSink`]
//! or format the [`crate::ObsRow`] projection instead.

use agent_runtime_core::event::Fingerprint;
use agent_runtime_core::event::{EventEnvelope, RuntimeEvent};
use agent_runtime_core::provider::HostedSearchAction;
use serde_json::Value;
use std::fmt::Display;

/// The stable snake_case discriminant of a [`RuntimeEvent`].
///
/// Matches the `event` serde tag, and is used both by [`log_line`] and by the
/// [`crate::ObsRow`] projection so a stored `event_type` column is filterable
/// without parsing the payload JSON. The match is exhaustive, so adding a new
/// event variant forces this table to be updated.
pub fn event_type(payload: &RuntimeEvent) -> &'static str {
    match payload {
        RuntimeEvent::SessionStarted => "session_started",
        RuntimeEvent::TurnStarted => "turn_started",
        RuntimeEvent::TurnSteerCommitted { .. } => "turn_steer_committed",
        RuntimeEvent::TurnSteerDiscarded { .. } => "turn_steer_discarded",
        RuntimeEvent::InternalTurnStarted { .. } => "internal_turn_started",
        RuntimeEvent::RegistrySnapshotSealed { .. } => "registry_snapshot_sealed",
        RuntimeEvent::ScopedViewDerived { .. } => "scoped_view_derived",
        RuntimeEvent::ModelProfileResolved { .. } => "model_profile_resolved",
        RuntimeEvent::ModelFallback { .. } => "model_fallback",
        RuntimeEvent::CapabilityRetrievalPerformed { .. } => "capability_retrieval_performed",
        RuntimeEvent::CapabilitiesActivated { .. } => "capabilities_activated",
        RuntimeEvent::ContextPlanned { .. } => "context_planned",
        RuntimeEvent::ContextCompacted { .. } => "context_compacted",
        RuntimeEvent::LcmLifecycle { .. } => "lcm_lifecycle",
        RuntimeEvent::PlanUpdated { .. } => "plan_updated",
        RuntimeEvent::GoalUpdated { .. } => "goal_updated",
        RuntimeEvent::CachePlanChanged { .. } => "cache_plan_changed",
        RuntimeEvent::BudgetFailure { .. } => "budget_failure",
        RuntimeEvent::ProviderAttemptStarted { .. } => "provider_attempt_started",
        RuntimeEvent::HostedSearch { .. } => "hosted_search",
        RuntimeEvent::TextDelta { .. } => "text_delta",
        RuntimeEvent::ReasoningDelta { .. } => "reasoning_delta",
        RuntimeEvent::ProviderAttemptOutputCommitted { .. } => "provider_attempt_output_committed",
        RuntimeEvent::ProviderAttemptOutputDiscarded { .. } => "provider_attempt_output_discarded",
        RuntimeEvent::ExternalText { .. } => "external_text",
        RuntimeEvent::ExternalReasoning { .. } => "external_reasoning",
        RuntimeEvent::ExternalSessionStarted { .. } => "external_session_started",
        RuntimeEvent::ExternalToolInvoked { .. } => "external_tool_invoked",
        RuntimeEvent::ExternalToolCompleted { .. } => "external_tool_completed",
        RuntimeEvent::ToolCallRequested { .. } => "tool_call_requested",
        RuntimeEvent::InteractionRequested { .. } => "interaction_requested",
        RuntimeEvent::InteractionResolved { .. } => "interaction_resolved",
        RuntimeEvent::ToolCallCompleted { .. } => "tool_call_completed",
        RuntimeEvent::Downgrade { .. } => "downgrade",
        RuntimeEvent::Usage { .. } => "usage",
        RuntimeEvent::CacheObservation { .. } => "cache_observation",
        RuntimeEvent::CacheStateChanged { .. } => "cache_state_changed",
        RuntimeEvent::CacheOperationPrepared { .. } => "cache_operation_prepared",
        RuntimeEvent::CacheOperationRejected { .. } => "cache_operation_rejected",
        RuntimeEvent::CacheOperationStarted { .. } => "cache_operation_started",
        RuntimeEvent::CacheOperationCompleted { .. } => "cache_operation_completed",
        RuntimeEvent::CacheAvailabilityEvidenceRecorded { .. } => {
            "cache_availability_evidence_recorded"
        }
        RuntimeEvent::CacheOperationSuspended { .. } => "cache_operation_suspended",
        RuntimeEvent::RateLimitObservation { .. } => "rate_limit_observation",
        RuntimeEvent::ProviderAttemptFinished { .. } => "provider_attempt_finished",
        RuntimeEvent::LimitReached { .. } => "limit_reached",
        RuntimeEvent::Error { .. } => "error",
        RuntimeEvent::TurnCompleted { .. } => "turn_completed",
        RuntimeEvent::ChildSpawned { .. } => "child_spawned",
        RuntimeEvent::ChildProgress { .. } => "child_progress",
        RuntimeEvent::ChildNeedsInput { .. } => "child_needs_input",
        RuntimeEvent::ChildOutcomesDelivered { .. } => "child_outcomes_delivered",
        RuntimeEvent::ChildCompleted { .. } => "child_completed",
        RuntimeEvent::ChildLimitReached { .. } => "child_limit_reached",
        RuntimeEvent::ChildStopped { .. } => "child_stopped",
        RuntimeEvent::ChildFailed { .. } => "child_failed",
        RuntimeEvent::SessionShutdown => "session_shutdown",
    }
}

/// Renders a single-line, key-first summary of an event envelope.
///
/// Shape: `#<seq> <ts>ms session=<id>[ turn=<id>] <summary>`.
pub fn log_line(env: &EventEnvelope) -> String {
    let turn = env
        .turn
        .as_ref()
        .map(|t| format!(" turn={t}"))
        .unwrap_or_default();
    format!(
        "#{seq} {ts}ms session={session}{turn} {summary}",
        seq = env.seq,
        ts = env.timestamp.as_millis(),
        session = env.session,
        summary = summary(&env.payload),
    )
}

fn summary(payload: &RuntimeEvent) -> String {
    match payload {
        RuntimeEvent::ModelFallback {
            from_provider,
            from_model,
            to_provider,
            to_model,
            reason,
            elapsed_ms,
            ..
        } => {
            format!(
                "model_fallback from={from_provider}/{from_model} to={to_provider}/{to_model} reason={reason:?} elapsed_ms={elapsed_ms}"
            )
        }
        RuntimeEvent::RegistrySnapshotSealed { snapshot, entries } => {
            format!("registry_snapshot_sealed snapshot={snapshot} entries={entries}")
        }
        RuntimeEvent::ScopedViewDerived {
            snapshot,
            view,
            visible_entries,
        } => format!(
            "scoped_view_derived snapshot={snapshot} view={view} visible_entries={visible_entries}"
        ),
        RuntimeEvent::ModelProfileResolved {
            provider,
            model,
            profile,
        } => format!("model_profile_resolved provider={provider} model={model} profile={profile}"),
        RuntimeEvent::CapabilityRetrievalPerformed {
            resolver_revision,
            index_revision,
            candidates,
        } => {
            let index = index_revision
                .as_ref()
                .map(|r| r.as_str().to_string())
                .unwrap_or_else(|| "none".to_string());
            let ids = candidates
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "capability_retrieval_performed resolver={resolver_revision} index={index} candidates={} {}",
                candidates.len(),
                clip(&ids, 200)
            )
        }
        RuntimeEvent::CapabilitiesActivated { epoch, activation } => {
            let ids = activation
                .iter()
                .map(|a| format!("{}@{}", a.id, a.revision))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "capabilities_activated epoch={epoch} count={} {}",
                activation.len(),
                clip(&ids, 200)
            )
        }
        RuntimeEvent::ContextPlanned {
            context,
            cache_plan,
            segment_count,
            totals,
            input_tokens,
            input_budget_tokens,
            reserved_tokens,
            confidence,
            capability_overflow_tokens,
            images_text_only,
            images_windowed,
        } => {
            let totals_str = totals
                .iter()
                .map(|(kind, tokens)| format!("{kind}={tokens}"))
                .collect::<Vec<_>>()
                .join(",");
            let overflow = capability_overflow_tokens
                .map(|tokens| format!(" capability_overflow={tokens}"))
                .unwrap_or_default();
            let text_only = if *images_text_only == 0 {
                String::new()
            } else {
                format!(" images_text_only={images_text_only}")
            };
            let windowed = if *images_windowed == 0 {
                String::new()
            } else {
                format!(" images_windowed={images_windowed}")
            };
            format!(
                "context_planned context={context} cache_plan={cache_plan} segments={segment_count} totals=[{}] input_tokens={input_tokens} input_budget={input_budget_tokens} reserved={reserved_tokens} confidence={confidence:?}{overflow}{text_only}{windowed}",
                totals_str
            )
        }
        RuntimeEvent::ContextCompacted {
            context,
            reason,
            evicted,
            summaries,
            reclaimed_tokens,
        } => format!(
            "context_compacted context={context} reason={reason:?} evicted={} summaries={} reclaimed_tokens={reclaimed_tokens}",
            evicted.len(),
            summaries.len()
        ),
        RuntimeEvent::LcmLifecycle {
            kind,
            reason,
            metadata,
        } => format!(
            "lcm_lifecycle kind={kind:?} reason={} timeline={} operation={} node={} operation_fingerprint={} source_fingerprint={} result_fingerprint={} child_ids={} dag_revision={} covered={}..{} covered_count={} child_count={} expanded_count={} input_tokens={} output_tokens={} reclaimed_tokens={} pressure_percent={} escalation_level={} policy_revision={} algorithm_revision={} model_revision={} sizer_revision={} guard_revision={} sensitivity={} trust={}",
            reason
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "none".to_owned()),
            optional_opaque_id(&metadata.timeline_id),
            optional_opaque_id(&metadata.operation_id),
            optional_opaque_id(&metadata.node_id),
            optional_display(&metadata.operation_fingerprint),
            optional_display(&metadata.source_fingerprint),
            optional_display(&metadata.result_fingerprint),
            opaque_id_list(&metadata.child_ids),
            optional_display(&metadata.dag_revision),
            optional_display(&metadata.covered_start),
            optional_display(&metadata.covered_end),
            optional_display(&metadata.covered_count),
            optional_display(&metadata.child_count),
            optional_display(&metadata.expanded_count),
            optional_display(&metadata.input_tokens),
            optional_display(&metadata.output_tokens),
            optional_display(&metadata.reclaimed_tokens),
            optional_display(&metadata.pressure_percent),
            optional_display(&metadata.escalation_level),
            optional_display(&metadata.policy_revision),
            optional_display(&metadata.algorithm_revision),
            optional_display(&metadata.model_revision),
            optional_display(&metadata.sizer_revision),
            optional_display(&metadata.guard_revision),
            metadata
                .sensitivity
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "none".to_owned()),
            metadata
                .trust
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "none".to_owned()),
        ),
        RuntimeEvent::PlanUpdated {
            revision,
            sensitivity,
            counts,
            items,
        } => format!(
            "plan_updated revision={revision} sensitivity={sensitivity:?} counts={} public_items={}",
            compact(&serde_json::to_value(counts).unwrap_or(Value::Null)),
            items.as_ref().map_or(0, Vec::len)
        ),
        RuntimeEvent::GoalUpdated {
            cause,
            sensitivity,
            goal,
        } => match goal {
            Some(goal) => format!(
                "goal_updated cause={cause:?} sensitivity={sensitivity:?} id={} generation={} status={:?} charged_tokens={:?} budget={:?}",
                goal.id, goal.generation, goal.status, goal.usage.charged_tokens, goal.token_budget
            ),
            None => format!(
                "goal_updated cause={cause:?} sensitivity={sensitivity:?} projection=metadata_only"
            ),
        },
        RuntimeEvent::CachePlanChanged {
            cache_plan,
            preserved_prefix_tokens,
            invalidated_prefix_tokens,
            provider_cache_supported,
            ..
        } => format!(
            "cache_plan_changed cache_plan={cache_plan} preserved={preserved_prefix_tokens} invalidated={invalidated_prefix_tokens} provider_cache_supported={provider_cache_supported}"
        ),
        RuntimeEvent::BudgetFailure {
            category,
            requested_tokens,
            limit_tokens,
        } => format!(
            "budget_failure category={category:?} requested={requested_tokens} limit={limit_tokens}"
        ),
        RuntimeEvent::ProviderAttemptStarted { index, model, .. } => {
            format!("provider_attempt_started model={model} index={index}")
        }
        RuntimeEvent::TextDelta {
            request,
            attempt,
            text,
        } => format!(
            "text_delta request={request} attempt={attempt} {}",
            clip(text, 120)
        ),
        RuntimeEvent::ReasoningDelta {
            request,
            attempt,
            text,
            redacted,
        } => {
            format!(
                "reasoning_delta request={request} attempt={attempt} redacted={redacted} {}",
                clip(text, 120)
            )
        }
        RuntimeEvent::ProviderAttemptOutputCommitted { request, attempt } => {
            format!("provider_attempt_output_committed request={request} attempt={attempt}")
        }
        RuntimeEvent::ProviderAttemptOutputDiscarded { request, attempt } => {
            format!("provider_attempt_output_discarded request={request} attempt={attempt}")
        }
        // Prose is withheld from the log line for the same reason committed
        // provider text is: it is model output, not a diagnostic.
        RuntimeEvent::ExternalText { text } => {
            format!("external_text chars={}", text.chars().count())
        }
        RuntimeEvent::ExternalReasoning { text } => {
            format!("external_reasoning chars={}", text.chars().count())
        }
        RuntimeEvent::ExternalSessionStarted { session } => {
            format!("external_session_started session={session}")
        }
        // Detail is backend-reported and may echo workspace content, so the
        // log line names the tool and withholds the payload, matching how
        // dispatched tool arguments are handled above.
        RuntimeEvent::ExternalToolInvoked { id, name, .. } => {
            format!("external_tool_invoked id={id} name={name}")
        }
        RuntimeEvent::ExternalToolCompleted { id, ok, .. } => {
            format!("external_tool_completed id={id} ok={ok}")
        }
        RuntimeEvent::ToolCallRequested {
            name,
            argument_keys,
            argument_fingerprint,
            arguments,
            ..
        } => {
            let keys = argument_keys.join(",");
            match arguments {
                Some(raw) => format!(
                    "tool_call_requested {name} keys=[{keys}] fp={argument_fingerprint} {}",
                    clip(&compact(raw), 200)
                ),
                None => {
                    format!("tool_call_requested {name} keys=[{keys}] fp={argument_fingerprint}")
                }
            }
        }
        RuntimeEvent::InteractionRequested {
            request,
            call,
            question_count,
            sensitivity,
        } => format!(
            "interaction_requested request={request} call={call} questions={question_count} sensitivity={sensitivity:?}"
        ),
        RuntimeEvent::InteractionResolved {
            request,
            call,
            outcome,
        } => format!("interaction_resolved request={request} call={call} outcome={outcome:?}"),
        RuntimeEvent::ToolCallCompleted { name, is_error, .. } => format!(
            "tool_call_completed {name} {}",
            if *is_error { "error" } else { "ok" }
        ),
        RuntimeEvent::Downgrade { capability, detail } => {
            format!("downgrade {capability}: {detail}")
        }
        RuntimeEvent::HostedSearch {
            action: Some(HostedSearchAction::OpenPage { url }),
            ..
        } => format!(
            "hosted_search action=open_page url={}",
            compact(&serde_json::to_value(url).unwrap_or(Value::Null))
        ),
        RuntimeEvent::HostedSearch {
            action: Some(HostedSearchAction::FindInPage { url, pattern }),
            ..
        } => format!(
            "hosted_search action=find_in_page url={} pattern={}",
            compact(&serde_json::to_value(url).unwrap_or(Value::Null)),
            compact(&serde_json::to_value(pattern).unwrap_or(Value::Null))
        ),
        RuntimeEvent::HostedSearch {
            action: None,
            query,
            sources,
        } => format!(
            "hosted_search query={} sources={}",
            compact(&serde_json::to_value(query).unwrap_or(Value::Null)),
            compact(&serde_json::to_value(sources).unwrap_or(Value::Null))
        ),
        RuntimeEvent::Usage { record } => format!(
            "usage source={:?} {}",
            record.source,
            compact(&serde_json::to_value(&record.delta).unwrap_or(Value::Null))
        ),
        RuntimeEvent::CacheObservation {
            request,
            attempt,
            cache_plan,
            cache_identity,
            read_tokens,
            write_tokens,
        } => format!(
            "cache_observation request={} attempt={} cache_plan={} cache_identity={} read={} write={}",
            optional_display(request),
            optional_display(attempt),
            optional_display(cache_plan),
            optional_display(&cache_identity.as_ref().map(|identity| identity.digest())),
            optional_display(read_tokens),
            optional_display(write_tokens),
        ),
        RuntimeEvent::CacheStateChanged {
            request,
            attempt,
            cache_plan,
            cache_identity,
            state,
            expected_read_tokens,
            observed_read_tokens,
            observed_write_tokens,
            missed_tokens,
            confidence,
        } => format!(
            "cache_state_changed request={request} attempt={attempt} cache_plan={cache_plan} cache_identity={} state={state:?} expected={} observed_read={} observed_write={} missed={} confidence={confidence:?}",
            optional_display(&cache_identity.as_ref().map(|identity| identity.digest())),
            optional_display(expected_read_tokens),
            optional_display(observed_read_tokens),
            optional_display(observed_write_tokens),
            optional_display(missed_tokens),
        ),
        RuntimeEvent::CacheOperationPrepared {
            operation,
            identity,
            purpose,
            ..
        } => format!(
            "cache_operation_prepared operation={operation} identity={} purpose={purpose:?}",
            identity.digest()
        ),
        RuntimeEvent::CacheOperationRejected {
            operation,
            request,
            attempt,
            identity,
            purpose,
            reason,
        } => format!(
            "cache_operation_rejected operation={operation} request={} attempt={} identity={} purpose={purpose:?} reason={reason:?}",
            optional_display(request),
            optional_display(attempt),
            identity.digest()
        ),
        RuntimeEvent::CacheOperationStarted {
            operation,
            identity,
            purpose,
            ..
        } => format!(
            "cache_operation_started operation={operation} identity={} purpose={purpose:?}",
            identity.digest()
        ),
        RuntimeEvent::CacheOperationCompleted {
            operation,
            identity,
            purpose,
            outcome,
            ..
        } => format!(
            "cache_operation_completed operation={operation} identity={} purpose={purpose:?} outcome={outcome:?}",
            identity.digest()
        ),
        RuntimeEvent::CacheAvailabilityEvidenceRecorded { evidence } => format!(
            "cache_availability_evidence_recorded identity={} source={:?} kind={:?}",
            evidence.identity.digest(),
            evidence.source,
            evidence.kind
        ),
        RuntimeEvent::CacheOperationSuspended {
            request,
            attempt,
            identity,
            operation,
            reason,
        } => format!(
            "cache_operation_suspended operation={} request={} attempt={} identity={} reason={reason:?}",
            optional_display(operation),
            optional_display(request),
            optional_display(attempt),
            identity.digest()
        ),
        RuntimeEvent::RateLimitObservation { attempt, snapshot } => {
            // Rendered from the most-consumed window: an observer line reports
            // the number that matters, and "unknown" when none was reported.
            let used = snapshot
                .most_consumed()
                .and_then(|window| window.used_percent_or_derived())
                .map_or_else(|| "unknown".to_owned(), |percent| format!("{percent:.1}%"));
            format!(
                "rate_limit_observation attempt={attempt} windows={} used={used}",
                snapshot.windows.len()
            )
        }
        RuntimeEvent::ProviderAttemptFinished {
            finish,
            retryable,
            error,
            ..
        } => {
            let error = error
                .as_ref()
                .map_or_else(String::new, |error| format!(" error={error}"));
            format!("provider_attempt_finished finish={finish:?} retryable={retryable}{error}")
        }
        RuntimeEvent::LimitReached { limit } => format!("limit_reached {limit:?}"),
        RuntimeEvent::Error { error } => format!("error {error}"),
        RuntimeEvent::TurnSteerCommitted { steer, ordinal } => {
            format!("turn_steer_committed steer={steer} ordinal={ordinal}")
        }
        RuntimeEvent::TurnSteerDiscarded {
            steer,
            ordinal,
            reason,
        } => format!("turn_steer_discarded steer={steer} ordinal={ordinal} reason={reason:?}"),
        RuntimeEvent::TurnCompleted {
            finish,
            visible_output,
        } => {
            if *visible_output {
                format!("turn_completed {finish:?}")
            } else {
                format!("turn_completed {finish:?} visible_output=false")
            }
        }
        RuntimeEvent::ChildSpawned {
            child,
            workspace,
            max_turns,
            max_tokens,
            deadline_ms,
        } => {
            let tokens = max_tokens.map_or("none".to_string(), |t| t.to_string());
            let deadline = deadline_ms.map_or("none".to_string(), |d| d.to_string());
            format!(
                "child_spawned child={child} workspace={workspace:?} max_turns={max_turns} max_tokens={tokens} deadline_ms={deadline}"
            )
        }
        RuntimeEvent::ChildProgress { child, phase } => {
            format!("child_progress child={child} phase={phase:?}")
        }
        RuntimeEvent::ChildNeedsInput {
            child,
            child_session,
            turn,
            call,
            request,
            question_ids,
            sensitivity,
        } => {
            format!(
                "child_needs_input child={child} child_session={child_session} turn={turn} \
                 call={call} request={request} questions={} sensitivity={sensitivity:?}",
                question_ids.len()
            )
        }
        RuntimeEvent::ChildOutcomesDelivered { children } => format!(
            "child_outcomes_delivered children={}",
            children
                .iter()
                .map(|child| child.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
        RuntimeEvent::ChildCompleted { child, result } => {
            format!("child_completed child={child} {}", clip(result, 200))
        }
        RuntimeEvent::ChildLimitReached { child, limit } => {
            format!("child_limit_reached child={child} limit={}", limit.as_str())
        }
        RuntimeEvent::ChildStopped { child, reason } => {
            format!("child_stopped child={child} reason={reason:?}")
        }
        RuntimeEvent::ChildFailed { child, error } => {
            format!("child_failed child={child} {error}")
        }
        RuntimeEvent::SessionStarted
        | RuntimeEvent::TurnStarted
        | RuntimeEvent::SessionShutdown => event_type(payload).to_string(),
        RuntimeEvent::InternalTurnStarted { source } => format!(
            "internal_turn_started kind={} source={} revision={} sensitivity={:?} goal={}",
            source.kind,
            source.id,
            source.revision,
            source.sensitivity,
            source.goal.as_ref().map_or_else(
                || "none".to_owned(),
                |goal| format!("{}@{}", goal.id, goal.generation)
            )
        ),
    }
}

/// Compact JSON rendering of a value (no whitespace).
fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "<unserializable>".to_string())
}

/// Displays an optional scalar without exposing Rust's `Some(...)` wrapper in
/// the compact human log. `none` remains distinct from an explicit `0`.
fn optional_display<T: Display>(value: &Option<T>) -> String {
    value
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| "none".to_string())
}

/// Renders an opaque LCM identity as a stable fingerprint. Timeline, node,
/// operation, child, and continuation ids are correlation handles—not log
/// content—and must never appear verbatim in ordinary observation output.
fn optional_opaque_id(value: &Option<String>) -> String {
    value
        .as_deref()
        .map(|id| Fingerprint::of(id.as_bytes()).to_string())
        .unwrap_or_else(|| "none".to_string())
}

/// Renders the individually listed child identities as stable fingerprints.
/// The aggregate child count remains a separate field so truncated lists are
/// distinguishable from complete ones.
fn opaque_id_list(values: &[String]) -> String {
    if values.is_empty() {
        return "none".to_owned();
    }
    values
        .iter()
        .map(|id| Fingerprint::of(id.as_bytes()).to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Clip a string to at most `max` characters, appending an ellipsis when cut.
/// Uses char boundaries so multi-byte text never panics.
fn clip(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let truncated: String = value.chars().take(max).collect();
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime_core::clock::Timestamp;
    use agent_runtime_core::ids::{AttemptId, EventId, RequestId, SessionId, ToolCallId, TurnId};

    fn envelope(turn: Option<&str>, payload: RuntimeEvent) -> EventEnvelope {
        EventEnvelope::new(
            7,
            EventId::new("evt-7"),
            SessionId::new("s-1"),
            turn.map(TurnId::new),
            Timestamp(1234),
            payload,
        )
    }

    #[test]
    fn event_type_matches_serde_tag() {
        let env = envelope(None, RuntimeEvent::SessionStarted);
        let json = serde_json::to_value(&env.payload).unwrap();
        assert_eq!(json["event"], event_type(&env.payload));
    }

    #[test]
    fn log_line_includes_seq_session_and_turn() {
        use agent_runtime_registry::Fingerprint;

        let env = envelope(
            Some("turn-2"),
            RuntimeEvent::ToolCallRequested {
                call: ToolCallId::new("call-1"),
                name: "read".to_string(),
                argument_keys: vec!["path".to_string()],
                argument_fingerprint: Fingerprint::of("path=a.txt"),
                arguments: None,
            },
        );
        let line = log_line(&env);
        assert!(line.starts_with("#7 1234ms session=s-1 turn=turn-2 "));
        assert!(line.contains("tool_call_requested read"));
        assert!(line.contains("keys=[path]"));
        assert!(
            !line.contains("a.txt"),
            "raw argument values must not appear by default"
        );
    }

    #[test]
    fn log_line_includes_raw_arguments_only_when_present() {
        use agent_runtime_registry::Fingerprint;

        let env = envelope(
            Some("turn-2"),
            RuntimeEvent::ToolCallRequested {
                call: ToolCallId::new("call-1"),
                name: "read".to_string(),
                argument_keys: vec!["path".to_string()],
                argument_fingerprint: Fingerprint::of("path=a.txt"),
                arguments: Some(serde_json::json!({ "path": "a.txt" })),
            },
        );
        let line = log_line(&env);
        assert!(
            line.contains("\"path\":\"a.txt\""),
            "a host that opted into raw arguments must see them rendered"
        );
    }

    #[test]
    fn clip_is_multibyte_safe() {
        let env = envelope(
            None,
            RuntimeEvent::TextDelta {
                request: RequestId::new("req-1"),
                attempt: AttemptId::new("att-1"),
                text: "记".repeat(300),
            },
        );
        // Must not panic on a multi-byte boundary and must be shortened.
        let line = log_line(&env);
        assert!(line.contains('…'));
    }

    #[test]
    fn capabilities_activated_renders_ids_and_revisions_only() {
        use agent_runtime_core::manifest::ActivatedCapability;
        use agent_runtime_registry::{RegistryId, RegistryRevision};

        let env = envelope(
            None,
            RuntimeEvent::CapabilitiesActivated {
                epoch: 1,
                activation: vec![ActivatedCapability::new(
                    RegistryId::skill("web-research"),
                    RegistryRevision::new("r1"),
                )],
            },
        );
        let line = log_line(&env);
        assert_eq!(event_type(&env.payload), "capabilities_activated");
        assert!(line.contains("epoch=1"));
        assert!(line.contains("count=1"));
        assert!(line.contains("skill:web-research@r1"));
    }

    #[test]
    fn context_planned_renders_bounded_metrics_only() {
        use std::collections::BTreeMap;

        use agent_runtime_core::event::EstimationConfidence;
        use agent_runtime_core::manifest::SegmentKind;
        use agent_runtime_registry::Fingerprint;

        for (images_text_only, images_windowed) in [(0, 0), (2, 0), (0, 3), (2, 3)] {
            let env = envelope(
                None,
                RuntimeEvent::ContextPlanned {
                    context: Fingerprint::of("context"),
                    cache_plan: Fingerprint::of("cache"),
                    segment_count: 3,
                    totals: BTreeMap::from([(SegmentKind::new("history"), 42)]),
                    input_tokens: 420,
                    input_budget_tokens: 8000,
                    reserved_tokens: 512,
                    confidence: EstimationConfidence::Estimated,
                    capability_overflow_tokens: Some(101),
                    images_text_only,
                    images_windowed,
                },
            );
            let line = log_line(&env);
            assert_eq!(event_type(&env.payload), "context_planned");
            assert!(line.contains("segments=3"));
            assert!(line.contains("history=42"));
            assert!(line.contains("input_tokens=420"));
            assert!(line.contains("input_budget=8000"));
            assert!(line.contains("reserved=512"));
            // Rendered only when there is one, so an ordinary plan stays quiet.
            assert!(line.contains("capability_overflow=101"), "{line}");
            assert_eq!(
                line.contains("images_text_only="),
                images_text_only != 0,
                "{line}"
            );
            assert_eq!(
                line.contains("images_windowed="),
                images_windowed != 0,
                "{line}"
            );
            if images_text_only != 0 {
                assert!(line.contains("images_text_only=2"), "{line}");
            }
            if images_windowed != 0 {
                assert!(line.contains("images_windowed=3"), "{line}");
            }
        }
    }

    #[test]
    fn lcm_lifecycle_renders_typed_metrics_without_content_or_authority() {
        use agent_runtime_core::event::{
            LcmLifecycleKind, LcmLifecycleMetadata, LcmLifecycleReason,
        };

        let env = envelope(
            None,
            RuntimeEvent::LcmLifecycle {
                kind: LcmLifecycleKind::DeterministicFallback,
                reason: Some(LcmLifecycleReason::NonShrinkingOutput),
                metadata: LcmLifecycleMetadata {
                    timeline_id: Some("timeline-1".into()),
                    operation_id: Some("operation-1".into()),
                    node_id: Some("node-1".into()),
                    input_tokens: Some(500),
                    output_tokens: Some(120),
                    reclaimed_tokens: Some(380),
                    ..LcmLifecycleMetadata::default()
                },
            },
        );
        let line = log_line(&env);
        assert_eq!(event_type(&env.payload), "lcm_lifecycle");
        assert!(line.contains("kind=DeterministicFallback"));
        assert!(line.contains("reason=NonShrinkingOutput"));
        assert!(line.contains(&format!("timeline={}", Fingerprint::of("timeline-1"))));
        assert!(!line.contains("timeline-1"));
        assert!(!line.contains("operation-1"));
        assert!(!line.contains("node-1"));
        assert!(line.contains("input_tokens=500"));
        assert!(line.contains("output_tokens=120"));
        assert!(line.contains("reclaimed_tokens=380"));
        assert!(!line.contains("summary body"));
        assert!(!line.contains("authorization"));
    }

    #[test]
    fn cache_events_render_presence_and_causal_identity_without_vendor_data() {
        use agent_runtime_core::event::{CacheState, EstimationConfidence};
        use agent_runtime_registry::Fingerprint;

        let observation = envelope(
            None,
            RuntimeEvent::CacheObservation {
                request: Some(RequestId::new("req-1")),
                attempt: Some(AttemptId::new("att-2")),
                cache_plan: Some(Fingerprint::of("plan-1")),
                cache_identity: None,
                read_tokens: Some(0),
                write_tokens: None,
            },
        );
        let line = log_line(&observation);
        assert_eq!(event_type(&observation.payload), "cache_observation");
        assert!(line.contains("request=req-1"));
        assert!(line.contains("attempt=att-2"));
        assert!(line.contains("read=0"));
        assert!(line.contains("write=none"));
        assert!(!line.contains("prompt"));

        let state = envelope(
            None,
            RuntimeEvent::CacheStateChanged {
                request: RequestId::new("req-1"),
                attempt: AttemptId::new("att-2"),
                cache_plan: Fingerprint::of("plan-1"),
                cache_identity: None,
                state: CacheState::MissObserved,
                expected_read_tokens: Some(105_000),
                observed_read_tokens: Some(0),
                observed_write_tokens: None,
                missed_tokens: Some(105_000),
                confidence: EstimationConfidence::Estimated,
            },
        );
        let line = log_line(&state);
        assert_eq!(event_type(&state.payload), "cache_state_changed");
        assert!(line.contains("state=MissObserved"));
        assert!(line.contains("expected=105000"));
        assert!(line.contains("observed_read=0"));
        assert!(line.contains("observed_write=none"));
        assert!(line.contains("missed=105000"));
    }
    #[test]
    fn hosted_search_renders_page_actions() {
        for (action, expected) in [
            (
                HostedSearchAction::OpenPage {
                    url: Some("https://rust.test".into()),
                },
                "hosted_search action=open_page url=\"https://rust.test\"",
            ),
            (
                HostedSearchAction::FindInPage {
                    url: Some("https://rust.test".into()),
                    pattern: Some("Rust".into()),
                },
                "hosted_search action=find_in_page url=\"https://rust.test\" pattern=\"Rust\"",
            ),
        ] {
            let event = RuntimeEvent::HostedSearch {
                action: Some(action),
                query: None,
                sources: Vec::new(),
            };
            let line = log_line(&envelope(Some("turn"), event));
            assert!(line.contains(expected), "{line}");
        }
    }

    #[test]
    fn hosted_search_renders_public_query_and_sources() {
        let event = RuntimeEvent::HostedSearch {
            action: None,
            query: Some("rust docs".into()),
            sources: vec![agent_runtime_core::provider::HostedSource {
                title: Some("Rust".into()),
                url: "https://rust.test".into(),
            }],
        };
        assert_eq!(event_type(&event), "hosted_search");
        let line = log_line(&envelope(Some("turn"), event));
        assert!(line.contains("rust docs"));
        assert!(line.contains("https://rust.test"));
        let empty: RuntimeEvent =
            serde_json::from_value(serde_json::json!({"event":"hosted_search"})).unwrap();
        assert_eq!(
            empty,
            RuntimeEvent::HostedSearch {
                action: None,
                query: None,
                sources: Vec::new()
            }
        );
    }
}
