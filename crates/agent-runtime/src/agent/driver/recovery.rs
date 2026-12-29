use super::*;

const TOOLS_CHANGED_BEFORE_RESULT: &str = "this unfinished action was not retried after the available tools changed; its outcome is unverified; inspect previous changes before retrying";
pub(super) const TURN_FAILED_BEFORE_RESULT: &str = "the turn failed before this action's result was recorded; it was not retried and its outcome is unverified; inspect previous changes before retrying";

/// Debug builds give an async fn's poll frame its own slot for every future
/// it awaits, so `resume` (one arm per checkpoint state) needed ~790 KiB of
/// stack before its continuation even started, leaving an imported or native
/// session resumed at `ModelResponseReady` within 64 KiB of a 2 MiB Tokio
/// worker stack. Constructing each awaited future inside this out-of-line
/// helper leaves only a pointer in the caller's frame.
#[inline(never)]
fn boxed<'f, F>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn Future<Output = F::Output> + Send + 'f>>
where
    F: Future + Send + 'f,
{
    Box::pin(make())
}

impl TurnMachine {
    /// Finalizes one validated non-terminal checkpoint from a turn that is
    /// no longer running as an explicit `Failed` terminal.
    ///
    /// Admission reconciliation calls this when new work arrives over a
    /// protected checkpoint whose turn ended without a durable terminal
    /// boundary. The interrupted turn's provider or tool outcome is
    /// indeterminate, so this never replays it: the turn is attributed an
    /// error and completes through the ordinary terminal publication path,
    /// keeping the checkpoint chain -- and therefore replay -- continuous.
    pub(super) async fn abandon(mut self, activation_changed: bool) {
        let checkpoint = self
            .checkpoint
            .as_ref()
            .expect("abandon requires a checkpoint")
            .clone();
        if let Err(error) = checkpoint.validate() {
            self.emit_non_durable_failure(error, checkpoint.visible_output);
            return;
        }
        if let Some(input) = checkpoint.internal_input.clone() {
            self.execution.begin_internal_turn(
                self.turn_id.clone(),
                checkpoint.active_history_start,
                self.driver.clock.now(),
                input,
            );
        } else {
            self.execution.begin_turn(
                self.turn_id.clone(),
                checkpoint.active_history_start,
                self.driver.clock.now(),
            );
        }
        let external_interrupted = self
            .driver
            .interrupts_external_checkpoint(&checkpoint.materialize());
        if activation_changed || external_interrupted {
            if external_interrupted {
                if let Some(abilities) = &self.execution.abilities {
                    abilities.discard_uncommitted_activation();
                }
            }
            self.close_unanswered_tool_calls(
                &checkpoint,
                if external_interrupted {
                    "indeterminate tool outcome after restart; the runtime did not replay this invocation"
                } else {
                    TOOLS_CHANGED_BEFORE_RESULT
                },
            );
            let finish = match &checkpoint.state {
                TurnState::Completing { finish, .. }
                | TurnState::PublishingTerminal { finish, .. } => finish.clone(),
                _ => TurnFinish::Failed,
            };
            self.emitter.emit(
                Some(self.turn_id.clone()),
                RuntimeEvent::Error {
                    error: RuntimeError::conflict(if external_interrupted {
                        "external turn interrupted by restart; finalized as failed without re-entering the backend or replaying host tools"
                    } else {
                        "available tools changed since this turn was saved; conversation restored without retrying the unfinished action; check previous changes before retrying"
                    }),
                },
            );
            // The fallback is local recovery, not another turn. In particular
            // do not invoke a summary/model/tool hook merely by opening it.
            self.close_and_discard_steers(discard_reason_for_finish(&finish));
            // A Completing record already owns its finish and provider-error
            // classification. Rewriting that payload is not an idempotent
            // transition; advance it directly to publication instead.
            if !matches!(
                checkpoint.state,
                TurnState::Completing { .. } | TurnState::PublishingTerminal { .. }
            ) {
                if let Err(error) = self
                    .transition(TurnState::Completing {
                        finish: finish.clone(),
                        visible_output: checkpoint.visible_output,
                        provider_error_kind: None,
                    })
                    .await
                {
                    self.emit_non_durable_failure(error, checkpoint.visible_output);
                    return;
                }
            }
            if !matches!(checkpoint.state, TurnState::PublishingTerminal { .. }) {
                if let Err(error) = self
                    .transition(TurnState::PublishingTerminal {
                        finish: finish.clone(),
                        visible_output: checkpoint.visible_output,
                    })
                    .await
                {
                    self.emit_non_durable_failure(error, checkpoint.visible_output);
                    return;
                }
            }
            self.publish_terminal(finish, checkpoint.visible_output)
                .await;
        } else {
            self.close_unanswered_tool_calls(&checkpoint, TURN_FAILED_BEFORE_RESULT);
            self.emitter.emit(
                Some(self.turn_id.clone()),
                RuntimeEvent::Error {
                    error: RuntimeError::conflict(
                        "interrupted turn left no durable terminal boundary; finalized as failed without replay",
                    ),
                },
            );
            self.complete(TurnFinish::Failed, checkpoint.visible_output)
                .await;
        }
    }

    /// Close only unmatched tool calls from a turn that will not finish its
    /// tool step. Committed results stay byte-for-byte intact; unknown
    /// outcomes never become a success claim or a replay of the original
    /// invocation.
    ///
    /// The model response that requested the calls is already canonical, so
    /// a turn that ends without closing them leaves an exchange the context
    /// planner rejects as `invalid_pairing` on every later turn.
    pub(super) fn close_unanswered_tool_calls(
        &self,
        checkpoint: &agent_runtime_core::checkpoint::JournalCheckpoint,
        reason: &str,
    ) {
        let known = match &checkpoint.state {
            TurnState::AwaitingApproval { slots, .. }
            | TurnState::AwaitingInteraction { slots, .. }
            | TurnState::ToolOutcomeReady { slots, .. }
            | TurnState::ExecutingTools { slots, .. } => slots
                .iter()
                .filter_map(|slot| {
                    if let ToolSlotCheckpoint::CanonicalResult(result) = slot {
                        Some((result.call_id.clone(), result.clone()))
                    } else {
                        None
                    }
                })
                .collect::<BTreeMap<_, _>>(),
            _ => BTreeMap::new(),
        };
        let calls = self.active_tool_calls(checkpoint.active_history_start);
        let mut state = self.state.lock().expect("session state poisoned");
        for call in calls {
            let already_recorded = state.history().iter().any(|message| {
                message.content.iter().any(|part| {
                    matches!(part, ContentPart::ToolResult(result) if result.call_id == call.id)
                })
            });
            if already_recorded {
                continue;
            }
            let result = known.get(&call.id).cloned().unwrap_or_else(|| {
                crate::tool::executor::error_block(&call, reason, self.driver.config.output_limit)
            });
            state.append_history([Message::tool_result(result.clone())]);
            self.emitter.emit(
                Some(self.turn_id.clone()),
                RuntimeEvent::ToolCallCompleted {
                    call: result.call_id,
                    name: result.name,
                    is_error: result.is_error,
                },
            );
        }
    }

    pub(super) async fn resume(mut self) {
        let checkpoint = self
            .checkpoint
            .as_ref()
            .expect("resume requires a checkpoint")
            .clone();
        if let Err(error) = checkpoint.validate() {
            self.emit_non_durable_failure(error, checkpoint.visible_output);
            return;
        }
        if let Some(input) = checkpoint.internal_input.clone() {
            self.execution.begin_internal_turn(
                self.turn_id.clone(),
                checkpoint.active_history_start,
                self.driver.clock.now(),
                input,
            );
        } else {
            self.execution.begin_turn(
                self.turn_id.clone(),
                checkpoint.active_history_start,
                self.driver.clock.now(),
            );
        }

        if let Some(error) = self.model_route_error.take() {
            self.emitter
                .emit(Some(self.turn_id.clone()), RuntimeEvent::Error { error });
            boxed(|| self.complete(TurnFinish::Failed, checkpoint.visible_output)).await;
            return;
        }
        if self.fallback_index > 0 {
            let profile = self.driver.planner(&self.execution).profile();
            self.emitter.emit(
                Some(self.turn_id.clone()),
                RuntimeEvent::ModelProfileResolved {
                    provider: profile.provider.clone(),
                    model: profile.model.clone(),
                    profile: profile.fingerprint(),
                },
            );
        }

        // Use the same interrupt branch as ResumeOrInterrupt: no backend,
        // prepared tool, approval, interaction, or commit hook is replayed.
        if self
            .driver
            .interrupts_external_checkpoint(&checkpoint.materialize())
        {
            // Boxed: external interruption must not inline another large recovery future.
            Box::pin(self.abandon(false)).await;
            return;
        }

        match checkpoint.state.clone() {
            #[cfg(feature = "external-agent")]
            TurnState::ExternalToolCall { .. } => {
                // Boxed: external interruption must not inline another large recovery future.
                Box::pin(self.abandon(false)).await;
            }
            TurnState::Accepted { .. } => {
                // The exact input is already present at active_history_start;
                // never append it again on recovery.
                boxed(|| {
                    self.run_loop(
                        checkpoint.active_history_start,
                        checkpoint.deadline,
                        0,
                        checkpoint.visible_output,
                    )
                })
                .await;
            }
            TurnState::LocalActionAccepted { request_id, call } => {
                self.emit_tool_requested(&call, false);
                if let Err(error) =
                    boxed(|| self.prepare_and_run_local(request_id, call, checkpoint.deadline))
                        .await
                {
                    self.emit_non_durable_failure(error, false);
                }
            }
            TurnState::LocalActionPrepared {
                request_id,
                call,
                prepared,
            } => {
                if let Err(error) = boxed(|| {
                    self.resume_local_prepared(request_id, call, prepared, checkpoint.deadline)
                })
                .await
                {
                    self.emit_non_durable_failure(error, false);
                }
            }
            TurnState::LocalActionExecuting {
                request_id, call, ..
            } => {
                let result = crate::tool::executor::error_block(
                    &call,
                    "indeterminate local tool outcome after restart; the runtime did not replay this invocation",
                    self.driver.config.output_limit,
                );
                if let Err(error) =
                    boxed(|| self.commit_local_result(request_id, call, result)).await
                {
                    self.emit_non_durable_failure(error, false);
                }
            }
            TurnState::LocalActionOutcomeReady {
                request_id,
                call,
                outcome,
            } => {
                if let Err(error) = boxed(|| {
                    self.process_local_outcome(request_id, call, outcome, checkpoint.deadline)
                })
                .await
                {
                    self.emit_non_durable_failure(error, false);
                }
            }
            TurnState::LocalActionResultReady { result, .. } => {
                self.publish_local_result(&result);
                if let Err(error) =
                    boxed(|| self.complete_local(local_finish(&result, &self.cancel))).await
                {
                    self.emit_non_durable_failure(error, false);
                }
            }
            TurnState::Planning { step } => {
                self.emit_child_delivery();
                boxed(|| {
                    self.run_loop(
                        checkpoint.active_history_start,
                        checkpoint.deadline,
                        step,
                        checkpoint.visible_output,
                    )
                })
                .await;
            }
            TurnState::CallingModel { .. } => {
                self.emitter.emit(
                    Some(self.turn_id.clone()),
                    RuntimeEvent::Error {
                        error: RuntimeError::conflict(
                            "provider outcome is indeterminate after restart; the request was not replayed",
                        ),
                    },
                );
                boxed(|| self.complete(TurnFinish::Failed, checkpoint.visible_output)).await;
            }
            TurnState::InternalAccepted { .. } => {
                boxed(|| {
                    self.run_loop(
                        checkpoint.active_history_start,
                        checkpoint.deadline,
                        0,
                        checkpoint.visible_output,
                    )
                })
                .await;
            }
            TurnState::ModelResponseReady {
                request_id,
                response,
                step,
            } => {
                boxed(|| {
                    self.resume_model_response(
                        request_id,
                        response,
                        step,
                        checkpoint.active_history_start,
                        checkpoint.deadline,
                        checkpoint.visible_output,
                    )
                })
                .await;
            }
            TurnState::AwaitingApproval {
                request_id,
                source_calls,
                slots,
                step,
            } => {
                let tool_calls = self.active_tool_calls(checkpoint.active_history_start);
                if tool_calls != source_calls {
                    self.emit_non_durable_failure(
                        RuntimeError::conflict(
                            "pending approval source calls do not match canonical history",
                        ),
                        checkpoint.visible_output,
                    );
                    return;
                }
                let prepared_batch = match boxed(|| {
                    self.resume_approval_batch(
                        &tool_calls,
                        &slots,
                        &request_id,
                        step,
                        checkpoint.deadline,
                    )
                })
                .await
                {
                    Ok(batch) => batch,
                    Err(error) => {
                        self.emit_non_durable_failure(error, checkpoint.visible_output);
                        return;
                    }
                };
                if let Err(error) = boxed(|| {
                    self.execute_prepared_tool_batch(
                        prepared_batch,
                        &request_id,
                        step,
                        checkpoint.deadline,
                    )
                })
                .await
                {
                    self.emit_non_durable_failure(error, checkpoint.visible_output);
                    return;
                }
                boxed(|| {
                    self.resume_after_tool_boundary(
                        checkpoint.active_history_start,
                        checkpoint.deadline,
                        step.saturating_add(1),
                        checkpoint.visible_output,
                    )
                })
                .await;
            }
            TurnState::ToolOutcomeReady {
                request_id,
                source_calls,
                slots,
                mut completed,
                outcome_index,
                outcome,
                step,
            } => {
                let tool_calls = self.active_tool_calls(checkpoint.active_history_start);
                if tool_calls != source_calls {
                    self.emit_non_durable_failure(
                        RuntimeError::conflict(
                            "raw tool outcome source calls do not match canonical history",
                        ),
                        checkpoint.visible_output,
                    );
                    return;
                }
                let Some(call) = source_calls.get(outcome_index).cloned() else {
                    self.emit_non_durable_failure(
                        RuntimeError::conflict(
                            "raw tool outcome no longer has a canonical source call",
                        ),
                        checkpoint.visible_output,
                    );
                    return;
                };
                if let Err(error) = boxed(|| {
                    self.process_and_commit_tool_outcome(
                        &request_id,
                        &source_calls,
                        &slots,
                        &mut completed,
                        outcome_index,
                        step,
                        &call,
                        outcome,
                    )
                })
                .await
                {
                    self.emit_non_durable_failure(error, checkpoint.visible_output);
                    return;
                }

                let suffix_start = outcome_index.saturating_add(1);
                if suffix_start < source_calls.len() {
                    let mut prepared_batch = match boxed(|| {
                        self.reauthorize_interaction_suffix(
                            &source_calls,
                            &slots,
                            suffix_start,
                            &request_id,
                            checkpoint.deadline,
                        )
                    })
                    .await
                    {
                        Ok(batch) => batch,
                        Err(error) => {
                            self.emit_non_durable_failure(error, checkpoint.visible_output);
                            return;
                        }
                    };
                    let interactions = self
                        .materialize_interaction_requests(&mut prepared_batch, checkpoint.deadline);
                    if let Err(error) = boxed(|| {
                        self.execute_prepared_segments(
                            prepared_batch,
                            interactions,
                            slots,
                            completed,
                            suffix_start,
                            &request_id,
                            step,
                            checkpoint.deadline,
                        )
                    })
                    .await
                    {
                        self.emit_non_durable_failure(error, checkpoint.visible_output);
                        return;
                    }
                }
                boxed(|| {
                    self.resume_after_tool_boundary(
                        checkpoint.active_history_start,
                        checkpoint.deadline,
                        step.saturating_add(1),
                        checkpoint.visible_output,
                    )
                })
                .await;
            }
            TurnState::ExecutingTools {
                request_id,
                source_calls,
                slots,
                mut completed,
                step,
            } => {
                // The latest committed result checkpoint is written before
                // its ToolCallCompleted event. Host journal reconciliation
                // truncates that crash-window tail at the checkpoint
                // watermark, so recovery republishes exactly the last
                // committed completion before handling the remaining calls.
                if let Some(last) = completed.last() {
                    self.emitter.emit(
                        Some(self.turn_id.clone()),
                        RuntimeEvent::ToolCallCompleted {
                            call: last.call_id.clone(),
                            name: last.name.clone(),
                            is_error: last.is_error,
                        },
                    );
                }
                let tool_calls = self.active_tool_calls(checkpoint.active_history_start);
                if tool_calls != source_calls {
                    self.emit_non_durable_failure(
                        RuntimeError::conflict(
                            "executing tool source calls do not match canonical history",
                        ),
                        checkpoint.visible_output,
                    );
                    return;
                }
                for (index, call) in tool_calls.into_iter().enumerate().skip(completed.len()) {
                    let block = match &slots[index] {
                        ToolSlotCheckpoint::CanonicalResult(result) => result.clone(),
                        ToolSlotCheckpoint::Prepared(prepared) => {
                            match self.checkpointed_interaction_request(
                                &call,
                                prepared,
                                checkpoint.deadline,
                            ) {
                                Ok(Some(request)) => {
                                    if let Err(error) = boxed(|| {
                                        self.transition(TurnState::AwaitingInteraction {
                                            request_id: request_id.clone(),
                                            source_calls: source_calls.clone(),
                                            slots: slots.clone(),
                                            completed: completed.clone(),
                                            interaction_index: index,
                                            request: request.clone(),
                                            response: None,
                                            step,
                                        })
                                    })
                                    .await
                                    {
                                        self.emit_non_durable_failure(
                                            error,
                                            checkpoint.visible_output,
                                        );
                                        return;
                                    }
                                    boxed(|| {
                                        self.resume_awaiting_interaction(
                                            request_id,
                                            source_calls,
                                            slots,
                                            completed,
                                            index,
                                            request,
                                            None,
                                            step,
                                            checkpoint.active_history_start,
                                            checkpoint.deadline,
                                            checkpoint.visible_output,
                                        )
                                    })
                                    .await;
                                    return;
                                }
                                Ok(None) => crate::tool::executor::error_block(
                                    &call,
                                    "indeterminate tool outcome after restart; the runtime did not replay this invocation",
                                    self.driver.config.output_limit,
                                ),
                                Err(error) => crate::tool::executor::error_block(
                                    &call,
                                    error.message,
                                    self.driver.config.output_limit,
                                ),
                            }
                        }
                    };
                    if let Err(error) = boxed(|| {
                        self.commit_tool_result(
                            &request_id,
                            &source_calls,
                            &slots,
                            &mut completed,
                            step,
                            block,
                        )
                    })
                    .await
                    {
                        self.emit_non_durable_failure(error, checkpoint.visible_output);
                        return;
                    }
                }
                self.driver.drain_injected(&self.state, &self.inbox);
                boxed(|| {
                    self.resume_after_tool_boundary(
                        checkpoint.active_history_start,
                        checkpoint.deadline,
                        step.saturating_add(1),
                        checkpoint.visible_output,
                    )
                })
                .await;
            }
            TurnState::Completing {
                finish,
                visible_output,
                provider_error_kind,
            } => {
                if checkpoint.internal_input.is_none()
                    && checkpoint.active_history_start == checkpoint.snapshot().history_len()
                {
                    if let Err(error) = boxed(|| self.complete_local(finish)).await {
                        self.emit_non_durable_failure(error, false);
                    }
                } else {
                    boxed(|| {
                        self.complete_with_provider_error(
                            finish,
                            visible_output,
                            provider_error_kind,
                        )
                    })
                    .await;
                }
            }
            TurnState::PublishingTerminal {
                finish,
                visible_output,
            } => {
                boxed(|| self.publish_terminal(finish, visible_output)).await;
            }
            TurnState::AwaitingInteraction {
                request_id,
                source_calls,
                slots,
                completed,
                interaction_index,
                request,
                response,
                step,
            } => {
                boxed(|| {
                    self.resume_awaiting_interaction(
                        request_id,
                        source_calls,
                        slots,
                        completed,
                        interaction_index,
                        request,
                        response,
                        step,
                        checkpoint.active_history_start,
                        checkpoint.deadline,
                        checkpoint.visible_output,
                    )
                })
                .await;
            }
            TurnState::CacheOperationPrepared { .. }
            | TurnState::CacheOperationStarted { .. }
            | TurnState::CacheOperationResultReady { .. }
            | TurnState::CacheOperationTerminal { .. } => {
                self.emit_non_durable_failure(
                    RuntimeError::conflict(
                        "cache checkpoints must be recovered by the session cache mechanism",
                    ),
                    checkpoint.visible_output,
                );
            }
            TurnState::Terminal { .. } => {}
            // A dependency can enable core's checkpoint feature independently
            // through Cargo feature unification. This driver cannot replay it.
            #[cfg(not(feature = "external-agent"))]
            #[allow(unreachable_patterns)]
            _ => {
                self.emitter.emit(
                    Some(self.turn_id.clone()),
                    RuntimeEvent::Error {
                        error: RuntimeError::conflict(
                            "external tool checkpoint requires the external-agent runtime feature",
                        ),
                    },
                );
                boxed(|| self.complete(TurnFinish::Failed, checkpoint.visible_output)).await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn resume_awaiting_interaction(
        &mut self,
        request_id: RequestId,
        source_calls: Vec<ToolCall>,
        slots: Vec<ToolSlotCheckpoint>,
        mut completed: Vec<ToolResultBlock>,
        interaction_index: usize,
        request: InteractionRequest,
        response: Option<InteractionResponse>,
        step: u32,
        active_history_start: usize,
        deadline: Deadline,
        visible_output: bool,
    ) {
        let tool_calls = self.active_tool_calls(active_history_start);
        if tool_calls != source_calls {
            self.emit_non_durable_failure(
                RuntimeError::conflict(
                    "pending interaction source calls do not match canonical history",
                ),
                visible_output,
            );
            return;
        }
        let response = match response {
            Some(response) => response,
            None => {
                self.emit_interaction_requested(&request);
                let response = self.await_interaction(&request).await;
                if let Err(error) = self
                    .transition(TurnState::AwaitingInteraction {
                        request_id: request_id.clone(),
                        source_calls: source_calls.clone(),
                        slots: slots.clone(),
                        completed: completed.clone(),
                        interaction_index,
                        request: request.clone(),
                        response: Some(response.clone()),
                        step,
                    })
                    .await
                {
                    self.emit_non_durable_failure(error, visible_output);
                    return;
                }
                response
            }
        };
        self.emit_interaction_resolved(&request, &response);

        let Some(ToolSlotCheckpoint::Prepared(prepared)) = slots.get(interaction_index) else {
            self.emit_non_durable_failure(
                RuntimeError::conflict("pending interaction lost its exact prepared action"),
                visible_output,
            );
            return;
        };
        let Some(tool) = self.driver.registry.get(prepared.tool()) else {
            self.emit_non_durable_failure(
                RuntimeError::conflict("pending interaction tool implementation is unavailable"),
                visible_output,
            );
            return;
        };
        let call = &source_calls[interaction_index];
        let outcome = match tool.resolve_interaction(prepared, &response) {
            Ok(outcome) => outcome,
            Err(error) => ToolOutcome::error(error.message),
        };
        if let Err(error) = self
            .process_and_commit_tool_outcome(
                &request_id,
                &source_calls,
                &slots,
                &mut completed,
                interaction_index,
                step,
                call,
                outcome,
            )
            .await
        {
            self.emit_non_durable_failure(error, visible_output);
            return;
        }

        let suffix_start = interaction_index.saturating_add(1);
        let mut prepared_batch = match self
            .reauthorize_interaction_suffix(
                &source_calls,
                &slots,
                suffix_start,
                &request_id,
                deadline,
            )
            .await
        {
            Ok(batch) => batch,
            Err(error) => {
                self.emit_non_durable_failure(error, visible_output);
                return;
            }
        };
        let interactions = self.materialize_interaction_requests(&mut prepared_batch, deadline);
        if let Err(error) = self
            .execute_prepared_segments(
                prepared_batch,
                interactions,
                slots,
                completed,
                suffix_start,
                &request_id,
                step,
                deadline,
            )
            .await
        {
            self.emit_non_durable_failure(error, visible_output);
            return;
        }
        self.resume_after_tool_boundary(
            active_history_start,
            deadline,
            step.saturating_add(1),
            visible_output,
        )
        .await;
    }

    pub(super) fn active_tool_calls(&self, active_history_start: usize) -> Vec<ToolCall> {
        let calls = self
            .state
            .lock()
            .expect("session state poisoned")
            .history()
            .iter()
            .skip(active_history_start)
            .rev()
            .find_map(|message| {
                let calls = message.tool_calls().cloned().collect::<Vec<_>>();
                (!calls.is_empty()).then_some(calls)
            })
            .unwrap_or_default();
        if !self
            .execution
            .abilities
            .as_ref()
            .is_some_and(|session| session.in_place())
        {
            return calls;
        }
        calls
            .into_iter()
            .map(|call| self.execution_call(&call).unwrap_or(call))
            .collect()
    }

    pub(super) async fn resume_model_response(
        &mut self,
        request_id: RequestId,
        response: AssembledModelResponse,
        step: u32,
        active_history_start: usize,
        deadline: Deadline,
        visible_output: bool,
    ) {
        let disposition = response_disposition(response.finish, &response.tool_calls);
        if disposition == ResponseDisposition::OutputLimit {
            self.emitter.emit(
                Some(self.turn_id.clone()),
                RuntimeEvent::ProviderAttemptOutputDiscarded {
                    request: request_id,
                    attempt: response.attempt.clone(),
                },
            );
            self.emitter.emit(
                Some(self.turn_id.clone()),
                RuntimeEvent::ProviderAttemptFinished {
                    attempt: response.attempt,
                    index: None,
                    max_attempts: None,
                    finish: response.finish,
                    retryable: false,
                    error: None,
                    retry_delay_ms: None,
                },
            );
            self.emitter.emit(
                Some(self.turn_id.clone()),
                RuntimeEvent::LimitReached {
                    limit: LimitKind::Output,
                },
            );
            self.complete(
                TurnFinish::LimitReached {
                    limit: LimitKind::Output,
                },
                visible_output,
            )
            .await;
            return;
        }
        if matches!(
            disposition,
            ResponseDisposition::Complete | ResponseDisposition::Continue
        ) {
            let mut parts = response.reasoning;
            if !response.text.is_empty() {
                parts.push(ContentPart::text(response.text));
            }
            if matches!(disposition, ResponseDisposition::Continue) {
                parts.extend(
                    response
                        .tool_calls
                        .iter()
                        .cloned()
                        .map(ContentPart::ToolCall),
                );
            }
            if !parts.is_empty() {
                self.state
                    .lock()
                    .expect("session state poisoned")
                    .append_history([Message::assistant(parts)]);
            }
        }

        // ModelResponseReady is durable before these two observer events.
        // A host truncates the journal at the checkpoint's next-sequence
        // watermark before recovery, so this is the one canonical commit of
        // the already assembled attempt and never another provider call.
        self.emitter.emit(
            Some(self.turn_id.clone()),
            RuntimeEvent::ProviderAttemptOutputCommitted {
                request: request_id.clone(),
                attempt: response.attempt.clone(),
            },
        );
        self.emitter.emit(
            Some(self.turn_id.clone()),
            RuntimeEvent::ProviderAttemptFinished {
                attempt: response.attempt.clone(),
                index: None,
                max_attempts: None,
                finish: response.finish,
                retryable: false,
                error: None,
                retry_delay_ms: None,
            },
        );

        match disposition {
            ResponseDisposition::Complete => match self.continue_after_complete(step).await {
                Ok(true) => {
                    self.run_loop(active_history_start, deadline, step, visible_output)
                        .await;
                }
                Ok(false) => {
                    self.complete(TurnFinish::Completed, visible_output).await;
                }
                Err(error) => self.emit_non_durable_failure(error, visible_output),
            },
            ResponseDisposition::OutputLimit => unreachable!("handled before output commit"),
            ResponseDisposition::Continue => {
                if let Err(error) = self
                    .execute_tool_step(
                        &response.tool_calls,
                        &response.advertised_tools,
                        &request_id,
                        step,
                        deadline,
                    )
                    .await
                {
                    self.emit_non_durable_failure(error, visible_output);
                    return;
                }
                if let Some(request) = self.execution.returned_interaction_id() {
                    self.complete(TurnFinish::NeedsInput { request }, visible_output)
                        .await;
                    return;
                }
                let next_step = step.saturating_add(1);
                if let Err(error) = self.commit_tool_boundary(next_step).await {
                    self.emit_non_durable_failure(error, visible_output);
                    return;
                }
                self.run_loop(active_history_start, deadline, next_step, visible_output)
                    .await;
            }
            ResponseDisposition::Filtered | ResponseDisposition::Malformed => {
                self.emitter.emit(
                    Some(self.turn_id.clone()),
                    RuntimeEvent::Error {
                        error: RuntimeError::conflict(
                            "checkpointed provider response is not safely continuable",
                        ),
                    },
                );
                self.complete(TurnFinish::Failed, visible_output).await;
            }
        }
    }
}
