use super::*;

impl DelegationCoordinator {
    /// Publish the task's steering target before announcing its start, then
    /// collect the outcome through the lossless turn handle rather than the
    /// bounded observability broadcast used by [`Self::spawn_monitor`].
    pub(super) fn track_child_turn(
        &self,
        child: ChildId,
        handle: SessionHandle,
        turn: TurnHandle,
        phase: ChildPhase,
    ) {
        let coordinator = self.inner.clone();
        if let Some(ChildBinding::Live { turn: target, .. }) = coordinator
            .children
            .lock()
            .expect("delegation children poisoned")
            .get_mut(&child)
            .map(|entry| &mut entry.binding)
        {
            *target = Some(Arc::new(turn.id().clone()));
        }
        coordinator.parent.inner().emitter.emit(
            None,
            RuntimeEvent::ChildProgress {
                child: child.clone(),
                phase,
            },
        );
        tokio::spawn(async move {
            let turn_id = turn.id().clone();
            let (finish, returned) = turn.outcome().await;
            if finish.is_some() {
                coordinator.parent.inner().emitter.emit(
                    None,
                    RuntimeEvent::ChildProgress {
                        child: child.clone(),
                        phase: ChildPhase::TurnFinished,
                    },
                );
            }
            let result = match (finish, returned) {
                (Some(TurnFinish::NeedsInput { request }), Some(exact))
                    if exact.id() == &request =>
                {
                    record_returned_input(&coordinator, &child, &handle, exact).await
                }
                (Some(TurnFinish::NeedsInput { .. }), _) => Err(RuntimeError::conflict(
                    "child completed with needs_input but its protected request was unavailable",
                )),
                (Some(TurnFinish::Completed), None) => {
                    match transfer_completed_result(
                        &coordinator,
                        &child,
                        &handle,
                        &turn_id,
                        last_assistant_text(&handle),
                    )
                    .await
                    {
                        Ok(result) => {
                            let outcome = ChildTaskOutcome::Completed {
                                child: child.clone(),
                                result,
                            };
                            record_turn_outcome(&coordinator, &child, turn_id, outcome).await
                        }
                        Err(error) => Err(error),
                    }
                }
                // The turn ended without an answer. Its last assistant
                // message is whatever the child said before the limit (an
                // output limit discards the response that ran over), so it
                // is reported as the limit, never as a result.
                (Some(TurnFinish::LimitReached { limit }), None) => {
                    match transfer_limit_outcome(&coordinator, &child, &handle, &turn_id, limit)
                        .await
                    {
                        Ok(outcome) => {
                            record_turn_outcome(&coordinator, &child, turn_id, outcome).await
                        }
                        Err(error) => Err(error),
                    }
                }
                _ => return,
            };
            if let Err(error) = result {
                if coordinator.factory.durability() == ChildDurability::Durable {
                    // A terminal checkpoint already exists, but the parent
                    // outcome/catalog save may have failed after the provider
                    // crossed its terminal boundary. Keep the child in a
                    // retryable metadata-only recovery state rather than
                    // converting an indeterminate persistence result into an
                    // irreversible child failure. `recover()` can reduce the
                    // protected checkpoint in this same process without
                    // rebuilding the provider or replaying the turn.
                    mark_terminal_recovery_pending(&coordinator, &child);
                    DelegationCoordinator {
                        inner: coordinator.clone(),
                    }
                    .spawn_child_persist(child.clone());
                } else {
                    update_status(&coordinator, &child, |status| {
                        status.state = ChildState::Failed;
                        status.updated_at = coordinator.parent.inner().shared.clock.now();
                    });
                    DelegationCoordinator {
                        inner: coordinator.clone(),
                    }
                    .spawn_child_persist(child.clone());
                    coordinator
                        .parent
                        .inner()
                        .emitter
                        .emit(None, RuntimeEvent::ChildFailed { child, error });
                }
            }
        });
    }

    /// Mirrors one child's canonical events onto the parent stream as
    /// attributed child lifecycle events, enforces the token budget, and
    /// resolves the terminal state exactly once.
    pub(super) fn spawn_monitor(
        &self,
        child: ChildId,
        handle: SessionHandle,
        mut events: crate::runtime::emitter::RuntimeEventStream,
        spec: &DurableChildSpec,
        durability: ChildDurability,
    ) {
        let coordinator = self.inner.clone();
        let max_tokens = spec.limits.max_tokens;
        tokio::spawn(async move {
            let parent_emitter = coordinator.parent.inner().emitter.clone();
            let mut tokens_used = coordinator
                .children
                .lock()
                .expect("delegation children poisoned")
                .get(&child)
                .map(|entry| entry.status.borrow().tokens_used)
                .unwrap_or(0);
            let mut terminal = false;
            // Every `TurnFinish::Failed` path in the driver emits the cause
            // as `RuntimeEvent::Error` immediately before it completes the
            // turn. Hold the most recent one so a failed child reports what
            // actually went wrong instead of a fixed internal string; the
            // parent has no other channel to learn it.
            let mut last_error: Option<RuntimeError> = None;
            while let Some(envelope) = events.next().await {
                match envelope.payload {
                    // A child's tool activity is deliberately not mirrored
                    // here. The parent stream carries delegation's
                    // boundaries; what the child *did* is presentation, and
                    // presentation has its own channel — the child's own
                    // event stream, which a host takes with
                    // [`DelegationCoordinator::child_events`]. Re-narrating
                    // it here would mean re-deriving, event by event, a
                    // vocabulary the child already speaks in full.
                    RuntimeEvent::TurnStarted => {
                        last_error = None;
                        update_status(&coordinator, &child, |status| {
                            // This stream can lag the turn-completion cell. A
                            // TurnStarted read after its turn already ended
                            // at a limit must not erase the limit it left.
                            if status.state == ChildState::Running {
                                status.last_error = None;
                            }
                        });
                    }
                    RuntimeEvent::Error { error } => {
                        last_error = Some(error);
                    }
                    RuntimeEvent::Usage { record } => {
                        tokens_used = tokens_used
                            .saturating_add(record.delta.get(CounterKind::InputUncached))
                            .saturating_add(record.delta.get(CounterKind::InputCached))
                            .saturating_add(record.delta.get(CounterKind::Output))
                            .saturating_add(record.delta.get(CounterKind::Reasoning));
                        update_status(&coordinator, &child, |status| {
                            status.tokens_used = tokens_used;
                            status.updated_at = coordinator.parent.inner().shared.clock.now();
                        });
                        if let Some(budget) = max_tokens {
                            if tokens_used > budget {
                                handle.cancel(CancelReason::LimitReached);
                            }
                        }
                    }
                    RuntimeEvent::TurnCompleted { finish, .. } => {
                        match finish {
                            // Normal and returned-input task outcomes use the
                            // lossless TurnHandle completion cell. This
                            // bounded broadcast is observability only.
                            TurnFinish::Completed
                            | TurnFinish::LimitReached { .. }
                            // The protected NeedsInput control path is the
                            // lossless turn-completion cell. This bounded
                            // broadcast is observability only and may lag.
                            | TurnFinish::NeedsInput { .. } => {}
                            TurnFinish::Cancelled { reason } => {
                                if durability == ChildDurability::Durable
                                    && reason == CancelReason::Shutdown
                                {
                                    update_status(&coordinator, &child, |status| {
                                        status.state = ChildState::Interrupted {
                                            resumable: false,
                                        };
                                        status.updated_at =
                                            coordinator.parent.inner().shared.clock.now();
                                    });
                                } else {
                                    terminal = true;
                                    if mark_child_stopped(
                                        &coordinator,
                                        &child,
                                        reason.clone(),
                                    ) {
                                        parent_emitter.emit(
                                            None,
                                            RuntimeEvent::ChildStopped {
                                                child: child.clone(),
                                                reason,
                                            },
                                        );
                                    }
                                }
                                break;
                            }
                            TurnFinish::Failed => {
                                terminal = true;
                                let error = child_failure(last_error.take());
                                update_status(&coordinator, &child, |status| {
                                    status.state = ChildState::Failed;
                                    // The same cause the event carries. A
                                    // parent that polls status instead of
                                    // watching the stream must not get a
                                    // failure with no reason attached.
                                    status.last_error = Some(error.clone());
                                    status.updated_at =
                                        coordinator.parent.inner().shared.clock.now();
                                });
                                parent_emitter.emit(
                                    None,
                                    RuntimeEvent::ChildFailed {
                                        child: child.clone(),
                                        error,
                                    },
                                );
                                break;
                            }
                        }
                    }
                    RuntimeEvent::SessionShutdown => {
                        if !terminal && durability == ChildDurability::Durable {
                            update_status(&coordinator, &child, |status| {
                                if status.state == ChildState::Running {
                                    status.state = ChildState::Interrupted { resumable: false };
                                }
                                status.updated_at = coordinator.parent.inner().shared.clock.now();
                            });
                        } else if !terminal {
                            terminal = true;
                            let reason = handle
                                .inner()
                                .cancel
                                .reason()
                                .unwrap_or(CancelReason::Shutdown);
                            if mark_child_stopped(&coordinator, &child, reason.clone()) {
                                parent_emitter.emit(
                                    None,
                                    RuntimeEvent::ChildStopped {
                                        child: child.clone(),
                                        reason,
                                    },
                                );
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }
            // The stream ended (child dropped or shut down). Resolve a
            // terminal state exactly once even without a SessionShutdown.
            if !terminal {
                if durability == ChildDurability::Durable {
                    update_status(&coordinator, &child, |status| {
                        if status.state == ChildState::Running {
                            status.state = ChildState::Interrupted { resumable: false };
                        }
                        status.updated_at = coordinator.parent.inner().shared.clock.now();
                    });
                } else {
                    let reason = handle
                        .inner()
                        .cancel
                        .reason()
                        .unwrap_or(CancelReason::Shutdown);
                    if mark_child_stopped(&coordinator, &child, reason.clone()) {
                        parent_emitter.emit(
                            None,
                            RuntimeEvent::ChildStopped {
                                child: child.clone(),
                                reason,
                            },
                        );
                    }
                }
            }
            {
                let mut children = coordinator
                    .children
                    .lock()
                    .expect("delegation children poisoned");
                if let Some(entry) = children.get_mut(&child) {
                    entry.binding = ChildBinding::Dormant;
                    entry.revision = entry.revision.saturating_add(1);
                }
            }
            let durable = DelegationCoordinator {
                inner: coordinator.clone(),
            };
            let _ = durable.persist_child(&child).await;
            let interrupted = coordinator
                .children
                .lock()
                .expect("delegation children poisoned")
                .get(&child)
                .map(|entry| entry.status.borrow().clone())
                .filter(|status| matches!(status.state, ChildState::Interrupted { .. }));
            if let Some(status) = interrupted {
                let resumable = status.resumable();
                parent_emitter.emit(
                    None,
                    RuntimeEvent::ChildProgress {
                        child: child.clone(),
                        phase: ChildPhase::Interrupted {
                            child_session: status.session,
                            resumable,
                        },
                    },
                );
            }
            release_capacity(&coordinator, &child);
            start_queued(&coordinator).await;
        });
    }

    pub(super) fn spawn_deadline_watchdog(&self, handle: SessionHandle, deadline_at: Timestamp) {
        let clock = self.inner.parent.inner().shared.clock.clone();
        tokio::spawn(async move {
            let remaining = deadline_at
                .as_millis()
                .saturating_sub(clock.now().as_millis());
            tokio::time::sleep(std::time::Duration::from_millis(remaining)).await;
            handle.cancel(CancelReason::Timeout);
            let _ = handle.shutdown().await;
        });
    }

    /// Watches the parent session and stops every live execution when it shuts
    /// down. Durable child sessions remain dormant for explicit recovery; an
    /// ephemeral child cannot outlive or restart after its parent process.
    pub(super) fn watch_parent_shutdown(&self) {
        let coordinator = self.clone();
        let mut events = self.inner.parent.subscribe();
        tokio::spawn(async move {
            while let Some(envelope) = events.next().await {
                if matches!(envelope.payload, RuntimeEvent::SessionShutdown) {
                    break;
                }
            }
            coordinator.stop_all(CancelReason::Shutdown).await;
        });
    }
}

pub(super) fn release_capacity(coordinator: &Arc<CoordinatorInner>, child: &ChildId) {
    let uses_shared = {
        let mut children = coordinator
            .children
            .lock()
            .expect("delegation children poisoned");
        children
            .get_mut(child)
            .map(|entry| {
                let used = entry.uses_shared_capacity;
                entry.uses_shared_capacity = false;
                used
            })
            .unwrap_or(false)
    };
    if uses_shared {
        if let Some(pool) = &coordinator.config.shared_capacity {
            pool.release();
        }
    }
}

/// Releases one retained-record admission reservation.  This is separate
/// from running capacity: a queued child holds the former while waiting for
/// the latter, and a failed construction must return both independently.
pub(super) fn release_retained_reservation(coordinator: &Arc<CoordinatorInner>) {
    let mut retained = coordinator
        .retained_reservations
        .lock()
        .expect("delegation retained reservations poisoned");
    *retained = retained.saturating_sub(1);
}

/// Starts the next queued spawn if a slot is free (queue policy only).
pub(super) async fn start_queued(coordinator: &Arc<CoordinatorInner>) {
    // One queue-drain invocation owns a bounded FIFO pass. If construction or
    // initial send fails for one item, advance to the next item while the
    // newly freed slot is still available; do not leave later queued work
    // stranded behind a failed head, and do not retry the same failed item in
    // a tight loop.
    loop {
        let next = {
            let mut reservations = coordinator
                .spawn_reservations
                .lock()
                .expect("delegation spawn reservations poisoned");
            let alive = coordinator
                .children
                .lock()
                .expect("delegation children poisoned")
                .values()
                .filter(|entry| {
                    !entry.status.borrow().state.is_terminal()
                        && matches!(entry.binding, ChildBinding::Live { .. })
                })
                .count();
            if alive.saturating_add(*reservations) >= coordinator.config.limits.max_running_children
            {
                return;
            }
            let mut queue = coordinator.queue.lock().expect("delegation queue poisoned");
            if queue.is_empty() {
                return;
            }
            *reservations = (*reservations).saturating_add(1);
            queue.remove(0)
        };
        let handle = DelegationCoordinator {
            inner: coordinator.clone(),
        };
        // A queued spawn was validated and authorized at submission; a
        // failure to start it now surfaces as a ChildFailed event so it is
        // not silently lost. `start_child` releases retained/shared capacity
        // for every pre-bind failure and terminates/releases a bound child if
        // its initial send fails.
        let started = handle
            .start_child(next.child.clone(), next.spec.clone(), true, true)
            .await;
        let mut reservations = coordinator
            .spawn_reservations
            .lock()
            .expect("delegation spawn reservations poisoned");
        *reservations = (*reservations).saturating_sub(1);
        drop(reservations);
        if let Err(err) = started {
            let shared_capacity_limit = err.kind == ErrorKind::Limit
                && err.message == "shared delegation capacity is exhausted";
            if shared_capacity_limit {
                // Another coordinator may own the process-wide slot. Keep
                // this item at the FIFO head with its retained reservation;
                // a later local slot release will retry it once, while this
                // invocation returns instead of spinning on the same Limit.
                coordinator
                    .queue
                    .lock()
                    .expect("delegation queue poisoned")
                    .insert(
                        0,
                        QueuedSpawn {
                            child: next.child,
                            spec: next.spec,
                        },
                    );
                schedule_shared_capacity_retry(coordinator);
                return;
            }
            coordinator.parent.inner().emitter.emit(
                None,
                RuntimeEvent::ChildFailed {
                    child: next.child,
                    error: err,
                },
            );
        }
    }
}

/// Arms one edge-triggered retry for a queue head blocked by process-wide
/// capacity. Keeping task creation outside `start_queued` avoids making that
/// async function recursively depend on its own `Send` bound.
fn schedule_shared_capacity_retry(coordinator: &Arc<CoordinatorInner>) {
    if coordinator
        .shared_capacity_retry_waiting
        .swap(true, Ordering::AcqRel)
    {
        return;
    }
    let Some(pool) = coordinator.config.shared_capacity.clone() else {
        coordinator
            .shared_capacity_retry_waiting
            .store(false, Ordering::Release);
        return;
    };
    let retry_coordinator = coordinator.clone();
    tokio::spawn(async move {
        pool.wait_for_release().await;
        retry_coordinator
            .shared_capacity_retry_waiting
            .store(false, Ordering::Release);
        start_queued(&retry_coordinator).await;
    });
}

/// The child's final answer: the last assistant message's visible text, or —
/// when a provider classified the entire answer as reasoning (observed with
/// OpenAI-compatible thinking models such as GLM) — its non-redacted
/// reasoning text. An empty result for a child that plainly answered would
/// let the parent conclude the child found nothing.
pub(super) fn last_assistant_text(handle: &SessionHandle) -> String {
    let history = handle.history();
    let Some(message) = history
        .iter()
        .rev()
        .find(|message| matches!(message.role, agent_runtime_core::content::Role::Assistant))
    else {
        return String::new();
    };
    let visible = message.joined_text();
    if !visible.is_empty() {
        return visible;
    }
    let mut reasoning = String::new();
    for part in &message.content {
        if let agent_runtime_core::content::ContentPart::Reasoning {
            text,
            redacted: false,
            ..
        } = part
        {
            if !reasoning.is_empty() {
                reasoning.push('\n');
            }
            reasoning.push_str(text);
        }
    }
    reasoning
}

/// A bounded, single-line-ish summary of host/model text for approval detail.
pub(super) fn clip_text(text: &str) -> String {
    const LIMIT: usize = 200;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(LIMIT).collect();
    clipped.push('…');
    clipped
}

/// The concatenated text parts of a task input.
pub(super) fn joined_input_text(input: &UserInput) -> String {
    let mut out = String::new();
    for part in &input.parts {
        if let Some(text) = part.as_text() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

/// What an approval surface shows for a spawn: the task summary and the
/// narrowing the child would run under. Never the full task verbatim past the
/// clip bound, and never anything the host did not already author or accept.
pub(super) fn spawn_detail(spec: &ChildSpec) -> serde_json::Value {
    serde_json::json!({
        "task": clip_text(&joined_input_text(&spec.task)),
        "tools": serde_json::to_value(&spec.tools).unwrap_or(serde_json::Value::Null),
        "workspace": serde_json::to_value(&spec.workspace).unwrap_or(serde_json::Value::Null),
        "max_turns": spec.limits.max_turns,
        "max_tokens": spec.limits.max_tokens,
        "deadline_ms": spec.limits.deadline_ms,
    })
}

pub(super) fn depth_violation() -> RuntimeError {
    RuntimeError::new(
        ErrorKind::Approval,
        "delegation depth violation: a child session cannot manage children",
    )
}

pub(super) fn unknown_child(child: &ChildId) -> RuntimeError {
    RuntimeError::new(ErrorKind::NotFound, format!("unknown child `{child}`"))
}

/// Names a failed child turn's cause on the parent stream.
///
/// The driver emits the cause as `RuntimeEvent::Error` immediately before it
/// completes a turn as [`TurnFinish::Failed`], and the parent sees only what
/// [`RuntimeEvent::ChildFailed`] carries. Reporting a fixed internal string
/// there discards the one description of the failure that ever existed: the
/// child's own journal is not retained and its events are not mirrored.
fn child_failure(cause: Option<RuntimeError>) -> RuntimeError {
    // Not every failing path names a cause first. Keep the original wording
    // rather than inventing one.
    let Some(cause) = cause else {
        return RuntimeError::new(ErrorKind::Internal, "child turn failed");
    };
    // The kind, retryability, and diagnostic evidence belong to the failure,
    // not to delegation. A parent that retries on `retryable` must see the
    // child's answer, not delegation's opinion of it.
    let RuntimeError {
        kind,
        message,
        retryable,
        metadata,
        class,
        retry_after_ms,
        limit_resets_at_ms,
        credential_recovery,
        lcm,
    } = cause;
    let mut reported = RuntimeError::new(kind, format!("child turn failed: {message}"))
        .with_metadata(metadata)
        .with_class(class);
    reported.retry_after_ms = retry_after_ms;
    reported.limit_resets_at_ms = limit_resets_at_ms;
    reported.credential_recovery = credential_recovery;
    reported.lcm = lcm;
    if retryable {
        reported.retryable()
    } else {
        reported
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_failed_status_carries_the_same_cause_as_the_event() {
        // The status snapshot and the event are the two ways a parent learns
        // an outcome; a cause on only one of them is a cause half the callers
        // cannot see.
        let cause = RuntimeError::new(ErrorKind::Config, "Gemini provider rejected the request");
        let reported = child_failure(Some(cause));
        let mut status = child_status_fixture();
        status.state = ChildState::Failed;
        status.last_error = Some(reported.clone());

        assert_eq!(
            status.last_error.as_ref().map(|error| &error.message),
            Some(&reported.message)
        );
        assert_eq!(
            status.last_error.as_ref().map(|error| error.kind),
            Some(ErrorKind::Config)
        );
    }

    #[test]
    fn a_status_error_is_dropped_from_the_wire_when_absent() {
        let status = child_status_fixture();
        let value = serde_json::to_value(&status).expect("a serializable status");
        assert!(
            value.get("last_error").is_none(),
            "an absent cause must not appear as a null a reader has to interpret"
        );
    }

    fn child_status_fixture() -> ChildStatus {
        ChildStatus {
            child: ChildId::new("child-1"),
            parent: SessionId::new("session-parent"),
            session: SessionId::new("session-child"),
            durability: ChildDurability::Ephemeral,
            state: ChildState::Running,
            workspace: WorkspacePolicy::ReadOnlyView,
            turns_used: 1,
            max_turns: 1,
            tokens_used: 0,
            last_result: None,
            last_artifacts: Vec::new(),
            updated_at: Timestamp::ZERO,
            incompatibility: None,
            last_error: None,
        }
    }
    use super::*;

    #[test]
    fn child_failure_reports_the_cause_the_child_named() {
        let cause = RuntimeError::new(ErrorKind::Config, "Gemini provider rejected the request");
        let reported = child_failure(Some(cause));
        assert_eq!(reported.kind, ErrorKind::Config);
        assert_eq!(
            reported.message,
            "child turn failed: Gemini provider rejected the request"
        );
        assert!(!reported.retryable);
    }

    #[test]
    fn child_failure_preserves_retryability_and_metadata() {
        let cause = RuntimeError::new(ErrorKind::Provider, "rate limit exceeded")
            .retryable()
            .with_metadata(
                agent_runtime_core::metadata::Metadata::new().with("retry_after_ms", "1000"),
            );
        let reported = child_failure(Some(cause));
        assert!(reported.retryable);
        assert_eq!(
            reported.metadata,
            agent_runtime_core::metadata::Metadata::new().with("retry_after_ms", "1000")
        );
    }

    #[test]
    fn child_failure_preserves_classification_and_recovery_evidence() {
        let mut cause = RuntimeError::new(ErrorKind::Provider, "rate limit exceeded").with_class(
            agent_runtime_core::error::FailureClass::RateLimited {
                stage: agent_runtime_core::error::FailureStage::Provider,
            },
        );
        cause.retry_after_ms = Some(25);
        cause.limit_resets_at_ms = Some(1_700_000_000_123);
        cause.credential_recovery = Some(
            agent_runtime_core::provider_credential::ProviderCredentialRecovery::RetryWithRenewedCredential,
        );

        let reported = child_failure(Some(cause.clone()));

        assert_eq!(reported.class, cause.class);
        assert_eq!(reported.retry_after_ms, cause.retry_after_ms);
        assert_eq!(reported.limit_resets_at_ms, cause.limit_resets_at_ms);
        assert_eq!(reported.credential_recovery, cause.credential_recovery);
    }

    #[test]
    fn child_failure_without_a_cause_keeps_the_original_wording() {
        let reported = child_failure(None);
        assert_eq!(reported.kind, ErrorKind::Internal);
        assert_eq!(reported.message, "child turn failed");
    }
}
