use super::*;
use crate::harness::protected_summary_from_patch;
use crate::runtime::engine::IDLE_BOUNDARY_NAMESPACE;

impl SessionHandle {
    /// Refuse idle work while a protected turn is unfinished.
    pub(crate) async fn idle_checkpoint_is_safe(&self) -> Result<bool, RuntimeError> {
        if !self.inner.execution.persistence.has_checkpoint_store() {
            return Ok(true);
        }
        let Some(checkpoint) = self
            .inner
            .execution
            .persistence
            .latest_checkpoint_view()
            .await?
        else {
            return Ok(true);
        };
        checkpoint.validate()?;
        Ok(matches!(
            checkpoint.state,
            TurnState::Terminal { .. } | TurnState::CacheOperationTerminal { .. }
        ))
    }

    /// Saves exact idle extension state, retaining the preceding turn identity.
    pub(crate) async fn protect_session_boundary(&self) -> Result<(), RuntimeError> {
        if !self.inner.execution.persistence.has_checkpoint_store() {
            return Ok(());
        }
        let previous = self
            .inner
            .execution
            .persistence
            .latest_checkpoint_view()
            .await?;
        let snapshot = self.checkpoint_snapshot()?;
        let sequence = self.inner.emitter.begin_checkpoint_barrier();
        let result = async {
            let next = match previous {
                Some(previous) => {
                    if !previous.state.is_terminal() {
                        return Err(RuntimeError::conflict(
                            "session boundary requires an idle terminal checkpoint",
                        ));
                    }
                    previous.refresh_terminal(snapshot, sequence, self.inner.shared.clock.now())?
                }
                None => JournalCheckpoint::session_boundary(snapshot, sequence)?,
            };
            self.inner
                .execution
                .persistence
                .save_checkpoint_view(&next)
                .await
        }
        .await;
        self.inner.emitter.end_checkpoint_barrier();
        result
    }

    /// Refreshes only post-terminal extension/usage progress. The existing
    /// checkpoint successor validator fences session, turn, history boundary,
    /// operation identity and monotonically increasing revisions.
    async fn checkpoint_idle_batch(&self) -> Result<bool, RuntimeError> {
        if !self.inner.execution.persistence.has_checkpoint_store() {
            return Ok(false);
        }
        let Some(previous) = self
            .inner
            .execution
            .persistence
            .latest_checkpoint_view()
            .await?
        else {
            return Ok(false);
        };
        if !previous.state.is_terminal() {
            return Err(RuntimeError::conflict(
                "idle LCM progress requires a terminal checkpoint",
            ));
        }
        let predecessor = previous.snapshot().usage_fingerprint()?;
        self.inner
            .execution
            .extension_state
            .lock()
            .expect("session extension state poisoned")
            .insert(
                IDLE_BOUNDARY_NAMESPACE.into(),
                VersionedSessionState::new(
                    agent_runtime_registry::RegistryRevision::new("lcm-idle-boundary-1"),
                    serde_json::json!({ "predecessor_usage": predecessor }),
                )
                .redaction_safe(),
            );
        let snapshot = self.checkpoint_snapshot()?;
        let sequence = self.inner.emitter.begin_checkpoint_barrier();
        let result = async {
            let next =
                previous.refresh_terminal(snapshot, sequence, self.inner.shared.clock.now())?;
            self.inner
                .execution
                .persistence
                .save_checkpoint_view(&next)
                .await
        }
        .await;
        self.inner.emitter.end_checkpoint_barrier();
        result?;
        Ok(true)
    }

    /// Applies one idle result and crosses the ordinary durable snapshot
    /// boundary. LCM's first pass therefore cannot reach its CAS mutation
    /// until its protected pending response and usage have been saved.
    async fn persist_idle_batch(&self, batch: &IdleCompactionBatch) -> Result<(), RuntimeError> {
        let previous_extensions = {
            let mut extensions = self
                .inner
                .execution
                .extension_state
                .lock()
                .expect("session extension state poisoned");
            let previous = batch
                .updates
                .iter()
                .map(|(namespace, _)| (namespace.clone(), extensions.get(namespace).cloned()))
                .collect::<Vec<_>>();
            for (namespace, state) in &batch.updates {
                extensions.insert(namespace.clone(), state.clone());
            }
            previous
        };
        let previous_usage = {
            let mut state = self.inner.state.lock().expect("session state poisoned");
            let previous = state.usage().records().len();
            for record in &batch.usage_records {
                state.record_usage(record.clone());
            }
            previous
        };
        let previous_marker = self
            .inner
            .execution
            .extension_state
            .lock()
            .expect("session extension state poisoned")
            .get(IDLE_BOUNDARY_NAMESPACE)
            .cloned();
        let rollback = |previous_extensions: Vec<(String, Option<VersionedSessionState>)>| {
            {
                let mut extensions = self
                    .inner
                    .execution
                    .extension_state
                    .lock()
                    .expect("session extension state poisoned");
                for (namespace, previous) in previous_extensions
                    .into_iter()
                    .chain([(IDLE_BOUNDARY_NAMESPACE.to_owned(), previous_marker)])
                {
                    match previous {
                        Some(state) => {
                            extensions.insert(namespace, state);
                        }
                        None => {
                            extensions.remove(&namespace);
                        }
                    }
                }
            }
            self.inner
                .state
                .lock()
                .expect("session state poisoned")
                .truncate_usage(previous_usage);
        };
        // Nothing from this batch may stay in memory without a saved
        // counterpart: a failed exact checkpoint rolls back the extension
        // updates, the usage records and the idle-boundary marker.
        let protected = match self.checkpoint_idle_batch().await {
            Ok(protected) => protected,
            Err(error) => {
                rollback(previous_extensions);
                return Err(error);
            }
        };
        let result = match self.journal_snapshot(true) {
            Ok(snapshot) => {
                self.inner
                    .execution
                    .persistence
                    .save_snapshot_view(&snapshot)
                    .await
            }
            Err(error) => Err(error),
        };
        // Once exact progress is durable, keep it on ordinary-save failure:
        // the exact checkpoint is its saved counterpart, and cold restore
        // rolls the ordinary ledger forward from its fenced predecessor. An
        // unprotected save failure still rolls back locally.
        if result.is_err() && !protected {
            rollback(previous_extensions);
        }
        result
    }

    fn emit_idle_batch(&self, boundary_turn: &TurnId, batch: &IdleCompactionBatch) {
        for record in &batch.usage_records {
            self.inner.emitter.emit(
                Some(boundary_turn.clone()),
                RuntimeEvent::Usage {
                    record: record.clone(),
                },
            );
        }
        for event in &batch.events {
            self.inner.emitter.emit(
                Some(boundary_turn.clone()),
                event.clone().into_runtime_event(),
            );
        }
    }

    #[cfg(feature = "lcm")]
    /// Attempts one LCM compaction at the current idle turn boundary.
    /// Returns lifecycle metadata and usage without exposing a summary body.
    pub async fn try_idle_compaction(&self) -> Result<IdleCompactionAdmission, RuntimeError> {
        Ok(
            match Box::pin(self.run_idle_compaction(IdleAttempt::Interval)).await? {
                IdleBoundaryAdmission::Accepted {
                    changed,
                    fallback_reason,
                    usage,
                    ..
                } => IdleCompactionAdmission::Accepted {
                    changed,
                    fallback_reason,
                    usage,
                },
                IdleBoundaryAdmission::Busy => IdleCompactionAdmission::Busy,
                IdleBoundaryAdmission::Shutdown => IdleCompactionAdmission::Shutdown,
            },
        )
    }

    /// Attempts one flat semantic compaction at the current idle turn boundary.
    ///
    /// Requires the flat summary component. The accepted result includes its
    /// protected summary and usage under `cache_idle_compaction`. The same
    /// admission, exact checkpoint, persistence and rollback rules as LCM apply;
    /// each idle interval permits one attempt, including a model fallback.
    pub async fn try_idle_semantic_compaction(
        &self,
    ) -> Result<SemanticIdleCompactionAdmission, RuntimeError> {
        self.run_semantic_compaction(IdleAttempt::Interval).await
    }

    /// Attempts one flat semantic compaction at the current idle turn boundary
    /// on an explicit host request, such as a user's manual compact command.
    ///
    /// Identical to [`Self::try_idle_semantic_compaction`] except that an
    /// earlier attempt in the same idle interval does not refuse it, so a host
    /// can retry after a failed or fallback summary without a new turn. Every
    /// other admission, checkpoint, persistence and rollback rule still
    /// applies, and the interval stays attempted for automatic callers.
    pub async fn try_manual_semantic_compaction(
        &self,
    ) -> Result<SemanticIdleCompactionAdmission, RuntimeError> {
        self.run_semantic_compaction(IdleAttempt::Manual).await
    }

    /// Requests flat compaction at an idle boundary, e.g. before a model
    /// handoff. `trigger_tokens` is an absolute input threshold no higher
    /// than the automatic one. `purpose` is a public accounting label.
    pub async fn try_semantic_compaction(
        &self,
        purpose: &str,
        trigger_tokens: u64,
    ) -> Result<SemanticIdleCompactionAdmission, RuntimeError> {
        self.run_semantic_compaction(IdleAttempt::Host(purpose, trigger_tokens))
            .await
    }

    async fn run_semantic_compaction(
        &self,
        attempt: IdleAttempt<'_>,
    ) -> Result<SemanticIdleCompactionAdmission, RuntimeError> {
        if self
            .inner
            .shared
            .driver
            .semantic_summary_revision()
            .is_none()
        {
            return Err(RuntimeError::config(
                "idle semantic compaction requires a configured flat summary component",
            ));
        }
        Ok(match Box::pin(self.run_idle_compaction(attempt)).await? {
            IdleBoundaryAdmission::Accepted {
                summary,
                semantic_fallback_reason,
                usage,
                ..
            } => SemanticIdleCompactionAdmission::Accepted {
                summary,
                fallback_reason: semantic_fallback_reason,
                usage,
            },
            IdleBoundaryAdmission::Busy => SemanticIdleCompactionAdmission::Busy,
            IdleBoundaryAdmission::Shutdown => SemanticIdleCompactionAdmission::Shutdown,
        })
    }

    async fn run_idle_compaction(
        &self,
        attempt: IdleAttempt<'_>,
    ) -> Result<IdleBoundaryAdmission, RuntimeError> {
        // Claim both admission layers before publishing the idle attempt.  In
        // particular, do not release `admission_gate` and then await
        // `turn_gate`: a user can otherwise win admission in that gap and the
        // idle operation would run against the new interval's history.
        let turn_gate = {
            let _admission = self
                .inner
                .admission_gate
                .lock()
                .expect("session admission gate poisoned");
            if self.inner.recovery_deferred {
                return Ok(IdleBoundaryAdmission::Busy);
            }
            let turns = self.inner.turns.lock().expect("session turns poisoned");
            if turns.shutting_down || self.inner.cancel.is_cancelled() {
                return Ok(IdleBoundaryAdmission::Shutdown);
            }
            if self.inner.user_submission_pending.load(Ordering::Acquire) != 0
                || turns.count != 0
                || (attempt == IdleAttempt::Interval
                    && self.inner.idle_compaction_attempted.load(Ordering::Acquire))
            {
                return Ok(IdleBoundaryAdmission::Busy);
            }
            let turn_gate = match self.inner.turn_gate.try_lock() {
                Ok(turn_gate) => turn_gate,
                Err(_) => return Ok(IdleBoundaryAdmission::Busy),
            };
            if self
                .inner
                .idle_compaction_inflight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Ok(IdleBoundaryAdmission::Busy);
            }
            turn_gate
        };
        // Keep the successful gate guard through snapshot, hook, and
        // persistence.  This prevents a turn admitted after the check from
        // changing the canonical boundary while compaction is in flight.
        let _turn_gate = turn_gate;

        let cache_activity = match CacheActivityGuard::enter(&self.inner) {
            Ok(activity) => activity,
            Err(_) => {
                self.inner
                    .idle_compaction_inflight
                    .store(false, Ordering::Release);
                return Ok(IdleBoundaryAdmission::Shutdown);
            }
        };
        let _idle = IdleCompactionGuard {
            inner: self.inner.clone(),
            _cache_activity: cache_activity,
        };
        if self.inner.cancel.is_cancelled() {
            return Ok(IdleBoundaryAdmission::Shutdown);
        }
        #[cfg(feature = "lcm")]
        if self.inner.shared.lcm.is_some() && !self.inner.execution.persistence.has_session_store()
        {
            return Ok(IdleBoundaryAdmission::Busy);
        }
        if !self.idle_checkpoint_is_safe().await? {
            return Ok(IdleBoundaryAdmission::Busy);
        }
        self.inner
            .idle_compaction_attempted
            .store(true, Ordering::Release);

        let (history, usage, boundary_turn) = {
            let state = self.inner.state.lock().expect("session state poisoned");
            let boundary_turn = state
                .manifests()
                .last()
                .map(|manifest| manifest.turn.clone())
                .unwrap_or_else(|| TurnId::new("idle-compaction-boundary"));
            (
                self.inner.execution.shared_history(
                    #[cfg(feature = "lcm")]
                    &self.inner.id,
                    state.history(),
                    #[cfg(feature = "lcm")]
                    self.inner.shared.lcm.as_ref(),
                ),
                Arc::from(state.usage().records().to_vec().into_boxed_slice()),
                boundary_turn,
            )
        };
        let extension_state = self
            .inner
            .execution
            .extension_state
            .lock()
            .expect("session extension state poisoned")
            .materialize();
        let committed_at = self.inner.shared.clock.now();
        let view = TurnCommitView {
            session: self.inner.id.clone(),
            turn: boundary_turn.clone(),
            finish: TurnFinish::Completed,
            provider_error_kind: None,
            visible_output: false,
            history,
            state: None,
            usage,
            started_at: committed_at,
            planned_input_tokens: None,
            committed_at,
        };
        let host = match attempt {
            IdleAttempt::Host(purpose, trigger) => Some((purpose, trigger)),
            _ => None,
        };
        let results = match self
            .inner
            .shared
            .driver
            .run_idle_compaction_hooks(
                &view,
                &extension_state,
                &self.inner.cancel,
                None,
                host,
                &self.inner.execution,
            )
            .await
        {
            Ok(results) => results,
            Err(_error) if self.inner.cancel.is_cancelled() => {
                return Ok(IdleBoundaryAdmission::Shutdown);
            }
            Err(error) => return Err(error),
        };
        let first_batch = IdleCompactionBatch::from_results(results, &extension_state)?;
        let _persist_gate = self.inner.persist_gate.lock().await;
        if self.inner.cancel.is_cancelled() {
            return Ok(IdleBoundaryAdmission::Shutdown);
        }
        self.persist_idle_batch(&first_batch).await?;
        self.emit_idle_batch(&boundary_turn, &first_batch);

        #[cfg(feature = "lcm")]
        if first_batch.retry_after_checkpoint {
            // Exactly one checkpointed retry is allowed. The first save above is
            // the durable handoff; only LCM is rerun, so unrelated hooks cannot
            // repeat work or publish a second idle operation.
            if self.inner.cancel.is_cancelled() {
                return Ok(IdleBoundaryAdmission::Shutdown);
            }
            let second_extension_state = self
                .inner
                .execution
                .extension_state
                .lock()
                .expect("session extension state poisoned")
                .materialize();
            let second_usage = self
                .inner
                .state
                .lock()
                .expect("session state poisoned")
                .usage()
                .records()
                .to_vec();
            let second_view = TurnCommitView {
                session: self.inner.id.clone(),
                turn: boundary_turn.clone(),
                finish: TurnFinish::Completed,
                provider_error_kind: None,
                visible_output: false,
                history: view.history.clone(),
                state: None,
                usage: Arc::from(second_usage.into_boxed_slice()),
                started_at: committed_at,
                planned_input_tokens: None,
                committed_at,
            };
            let second_results = match self
                .inner
                .shared
                .driver
                .run_idle_compaction_hooks(
                    &second_view,
                    &second_extension_state,
                    &self.inner.cancel,
                    Some(LCM_COMPONENT_ID),
                    None,
                    &self.inner.execution,
                )
                .await
            {
                Ok(results) => results,
                Err(_error) if self.inner.cancel.is_cancelled() => {
                    return Ok(IdleBoundaryAdmission::Shutdown);
                }
                Err(error) => return Err(error),
            };
            let second_batch =
                IdleCompactionBatch::from_results(second_results, &second_extension_state)?;
            if second_batch.retry_after_checkpoint {
                return Err(RuntimeError::conflict(
                    "idle LCM compaction exceeded its two-pass retry bound",
                ));
            }
            self.persist_idle_batch(&second_batch).await?;
            self.emit_idle_batch(&boundary_turn, &second_batch);

            let mut usage = first_batch.usage.clone();
            usage.merge(&second_batch.usage);
            return Ok(IdleBoundaryAdmission::Accepted {
                changed: first_batch.changed || second_batch.changed,
                fallback_reason: first_batch.fallback_reason.or(second_batch.fallback_reason),
                usage,
                summary: second_batch.summary.or(first_batch.summary),
                semantic_fallback_reason: first_batch
                    .semantic_fallback_reason
                    .or(second_batch.semantic_fallback_reason),
            });
        }
        Ok(IdleBoundaryAdmission::Accepted {
            #[cfg(feature = "lcm")]
            changed: first_batch.changed,
            #[cfg(feature = "lcm")]
            fallback_reason: first_batch.fallback_reason,
            usage: first_batch.usage,
            summary: first_batch.summary,
            semantic_fallback_reason: first_batch.semantic_fallback_reason,
        })
    }
}

#[cfg(feature = "lcm")]
impl std::fmt::Debug for IdleCompactionAdmission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Accepted {
                changed,
                fallback_reason,
                usage,
            } => formatter
                .debug_struct("IdleCompactionAdmission::Accepted")
                .field("changed", changed)
                .field("fallback_reason", fallback_reason)
                .field("usage", usage)
                .finish(),
            Self::Busy => formatter.write_str("IdleCompactionAdmission::Busy"),
            Self::Shutdown => formatter.write_str("IdleCompactionAdmission::Shutdown"),
        }
    }
}

impl std::fmt::Debug for SemanticIdleCompactionAdmission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Accepted {
                summary,
                fallback_reason,
                usage,
            } => formatter
                .debug_struct("SemanticIdleCompactionAdmission::Accepted")
                .field("has_summary", &summary.is_some())
                .field("fallback_reason", fallback_reason)
                .field("usage", usage)
                .finish(),
            Self::Busy => formatter.write_str("SemanticIdleCompactionAdmission::Busy"),
            Self::Shutdown => formatter.write_str("SemanticIdleCompactionAdmission::Shutdown"),
        }
    }
}

impl Drop for IdleCompactionGuard {
    fn drop(&mut self) {
        self.inner
            .idle_compaction_inflight
            .store(false, Ordering::Release);
    }
}

/// Whether an idle compaction honours the once-per-interval gate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IdleAttempt<'a> {
    Host(&'a str, u64),
    /// Refused once the current idle interval has had an attempt.
    Interval,
    /// Host-requested; may repeat within an interval.
    Manual,
}

#[allow(clippy::large_enum_variant)]
enum IdleBoundaryAdmission {
    Accepted {
        #[cfg(feature = "lcm")]
        changed: bool,
        #[cfg(feature = "lcm")]
        fallback_reason: Option<LcmLifecycleReason>,
        usage: UsageDelta,
        summary: Option<ProtectedSemanticSummary>,
        semantic_fallback_reason: Option<String>,
    },
    Busy,
    Shutdown,
}

#[derive(Debug)]
struct IdleCompactionBatch {
    updates: Vec<(String, VersionedSessionState)>,
    usage_records: Vec<UsageRecord>,
    events: Vec<HarnessEvent>,
    #[cfg(feature = "lcm")]
    changed: bool,
    #[cfg(feature = "lcm")]
    fallback_reason: Option<LcmLifecycleReason>,
    usage: UsageDelta,
    #[cfg(feature = "lcm")]
    retry_after_checkpoint: bool,
    summary: Option<ProtectedSemanticSummary>,
    semantic_fallback_reason: Option<String>,
}

impl IdleCompactionBatch {
    fn from_results(
        results: Vec<(ComponentDescriptor, IdleCompactionResult)>,
        _previous_extensions: &BTreeMap<String, VersionedSessionState>,
    ) -> Result<Self, RuntimeError> {
        let mut updates = Vec::new();
        let mut usage_records = Vec::new();
        let mut events = Vec::new();
        #[cfg(feature = "lcm")]
        let mut changed = false;
        #[cfg(feature = "lcm")]
        let mut fallback_reason = None;
        let mut usage = UsageDelta::new();
        #[cfg(feature = "lcm")]
        let mut retry_after_checkpoint = false;
        let mut summary = None;
        let mut semantic_fallback_reason = None;
        for (descriptor, result) in results {
            if descriptor.id().as_str() == SEMANTIC_SUMMARY_COMPONENT_ID {
                summary = protected_summary_from_patch(&result.patch)?;
            }
            if semantic_fallback_reason.is_none() {
                semantic_fallback_reason =
                    result.patch.events.iter().find_map(|event| match event {
                        HarnessEvent::SemanticSummaryFallback { reason } => Some(reason.clone()),
                        _ => None,
                    });
            }
            #[cfg(feature = "lcm")]
            if descriptor.id().as_str() == LCM_COMPONENT_ID {
                if let Some(state) = result.patch.state.as_ref() {
                    let next = state.clone().into_state();
                    changed = changed
                        || _previous_extensions
                            .get(LCM_COMPONENT_ID)
                            .is_none_or(|previous| previous != &next);
                }
                if fallback_reason.is_none() {
                    fallback_reason = result.patch.events.iter().find_map(|event| match event {
                        HarnessEvent::LcmLifecycle {
                            kind: LcmLifecycleKind::Failure,
                            reason,
                            ..
                        } => *reason,
                        _ => None,
                    });
                }
                retry_after_checkpoint |= result.retry_after_checkpoint;
            }
            if let Some(state) = result.patch.state {
                updates.push((descriptor.id().as_str().to_owned(), state.into_state()));
            }
            for record in &result.patch.usage {
                usage.merge(&record.delta);
            }
            usage_records.extend(result.patch.usage);
            events.extend(result.patch.events);
        }
        Ok(Self {
            updates,
            usage_records,
            events,
            #[cfg(feature = "lcm")]
            changed,
            #[cfg(feature = "lcm")]
            fallback_reason,
            usage,
            #[cfg(feature = "lcm")]
            retry_after_checkpoint,
            summary,
            semantic_fallback_reason,
        })
    }
}
