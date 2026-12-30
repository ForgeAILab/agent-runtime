//! Flat summary admission. The next provider call must see the same
//! projection from live state as it would from a recovered Planning record.
use super::turn::await_harness_phase;
use super::*;
use crate::harness::SemanticSummaryCoordinator;
use agent_runtime_core::usage::SummaryReason;

impl TurnMachine {
    pub(super) async fn summarize_step(
        &mut self,
        flat: &SemanticSummaryCoordinator,
        history: &Arc<[Message]>,
        active: usize,
        count: u64,
        step: u32,
        deadline: Deadline,
    ) -> Result<bool, RuntimeError> {
        if count < flat.threshold() {
            return Ok(false);
        }
        let now = self.driver.clock.now();
        let view = TurnCommitView {
            session: self.emitter.session().clone(),
            turn: self.turn_id.clone(),
            finish: TurnFinish::Completed,
            provider_error_kind: None,
            visible_output: self.checkpoint.as_ref().is_some_and(|c| c.visible_output),
            history: history.clone(),
            state: self
                .execution
                .extension_state
                .lock()
                .expect("session extension state poisoned")
                .get(SEMANTIC_SUMMARY_COMPONENT_ID)
                .cloned(),
            usage: self
                .state
                .lock()
                .expect("session state poisoned")
                .usage()
                .records()
                .into(),
            started_at: self
                .execution
                .active_turn_started_at(&self.turn_id)
                .unwrap_or(now),
            planned_input_tokens: Some(count),
            committed_at: now,
        };
        let patch = await_harness_phase(
            flat.summarize(
                &view,
                SEMANTIC_SUMMARY_PURPOSE,
                SummaryReason::InsideTurn,
                Some(active),
                None,
                self.driver.planner(&self.execution).sizer(),
            ),
            &self.cancel,
            deadline,
            self.driver.clock.clone(),
            "summarizing a tool exchange",
        )
        .await?;
        if patch.usage.is_empty() {
            return Ok(false);
        }
        let changed = patch.state.is_some();
        if let Some(state) = patch.state {
            self.execution
                .extension_state
                .lock()
                .expect("session extension state poisoned")
                .insert(SEMANTIC_SUMMARY_COMPONENT_ID.to_owned(), state.into_state());
        }
        for record in patch.usage {
            self.state
                .lock()
                .expect("session state poisoned")
                .record_usage(record.clone());
            self.emitter
                .emit(Some(self.turn_id.clone()), RuntimeEvent::Usage { record });
        }
        for event in patch.events {
            self.emitter
                .emit(Some(self.turn_id.clone()), event.into_runtime_event());
        }
        self.transition(TurnState::Planning { step }).await?;
        Ok(changed)
    }
}
