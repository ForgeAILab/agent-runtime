//! End-to-end single-turn multi-step intra-turn compaction through the live runtime.
//!
//! Verifies that a single-turn coding loop with large unsigned reasoning and
//! large tool outputs fits under a tight model input budget via intra-turn
//! structural compaction while keeping canonical `session.snapshot().history`
//! completely unmutated.

use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use agent_runtime::context::{CompactionPolicy, ContextPolicy, StructuralCompactor};
use agent_runtime::core::catalog::{ModelLimits, ResolvedModelProfile};
use agent_runtime::prelude::*;
use agent_runtime::provider::fake::{
    FakeProvider, ScriptedStream, tool_call_fragments, usage_event,
};
use agent_runtime::registry::RegistryRevision;
use agent_runtime::runtime::{RuntimeBuilder, StartSession};

#[derive(Debug)]
struct VerboseReadTool;

#[async_trait]
impl LegacyTool for VerboseReadTool {
    fn name(&self) -> &str {
        "verbose_read"
    }

    fn description(&self) -> &str {
        "Returns a large deterministic payload for a step."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "step": { "type": "integer" } },
            "required": ["step"],
            "additionalProperties": false
        })
    }

    fn effects(&self) -> ToolEffects {
        ToolEffects::new(vec![])
    }

    async fn invoke_legacy(
        &self,
        arguments: Value,
        _ctx: &InvocationContext,
    ) -> Result<ToolOutcome, RuntimeError> {
        let step = arguments["step"].as_u64().unwrap_or(0);
        Ok(ToolOutcome::text(format!(
            "verbose-output-step-{step}: {}",
            "x".repeat(2_000)
        )))
    }
}

fn scripted_multi_step_provider(steps: usize) -> FakeProvider {
    let mut streams = Vec::with_capacity(steps + 1);
    for step in 0..steps {
        let mut events = vec![ProviderStreamEvent::ReasoningDelta {
            text: format!("step-{step}-reasoning: {}", "r".repeat(1_200)),
            redacted: false,
            signature: None,
        }];
        events.extend(tool_call_fragments(
            0,
            &format!("call-{step}"),
            "verbose_read",
            &format!(r#"{{"step":{step}}}"#),
        ));
        events.push(usage_event(10, 5));
        events.push(ProviderStreamEvent::Finish {
            reason: FinishReason::ToolCalls,
        });
        streams.push(ScriptedStream::new(events));
    }
    streams.push(ScriptedStream::new(vec![
        ProviderStreamEvent::TextDelta {
            text: "all steps completed".into(),
        },
        usage_event(10, 5),
        ProviderStreamEvent::Finish {
            reason: FinishReason::Stop,
        },
    ]));

    FakeProvider::new("fake", Capabilities::basic_streaming(), streams)
}

#[tokio::test]
async fn single_turn_multi_step_loop_compacts_under_tight_budget_without_mutating_canonical_history()
 {
    let steps = 6usize;
    let provider = Arc::new(scripted_multi_step_provider(steps));

    // Tight input budget: 2,800 context - 200 output reserve = 2,600 input tokens.
    // Uncompacted, 6 steps of 1,200-char reasoning + 2,000-char tool output
    // (~800 tokens/step = ~4,800+ tokens) far exceed 2,600 tokens.
    let runtime = RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(2_800, 2_800, 200),
        ))
        .context_policy(ContextPolicy::new(RegistryRevision::new("ctx-1"), 200, 0))
        .compactor(StructuralCompactor::new(CompactionPolicy::new(
            RegistryRevision::new("compact-intra-1"),
            2_000,
            1_800,
        )))
        .provider(provider.clone())
        .approval(Arc::new(AllowAll))
        .tool(Arc::new(VerboseReadTool))
        .system_prompt("You are a coding assistant.")
        .build()
        .expect("runtime builds");

    let session = runtime
        .start_session(StartSession::new())
        .await
        .expect("session starts");

    session
        .run(UserInput::text("inspect all 6 modules"))
        .await
        .expect("single-turn multi-step loop must succeed via intra-turn compaction");

    let snapshot = session.snapshot();
    assert!(
        snapshot.history.last().is_some_and(
            |m| m.role == Role::Assistant && m.joined_text().contains("all steps completed")
        ),
        "turn must complete with final assistant answer"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), steps + 1);

    // The final provider request must have compacted older tool outputs while
    // keeping the initial user prompt intact.
    let final_request = requests.last().expect("final request");
    assert!(
        final_request
            .messages
            .iter()
            .any(|m| m.role == Role::User && m.joined_text() == "inspect all 6 modules"),
        "initial user prompt must survive in final request"
    );
    let final_serialized = serde_json::to_string(&final_request.messages).unwrap();
    assert!(
        final_serialized.contains("[truncated by compaction]")
            || final_request.messages.len() < 2 + steps * 2,
        "final request must show intra-turn compaction took effect"
    );

    // Canonical session snapshot history must remain completely unmutated:
    // every step's full 2,000-char tool output and 1,200-char reasoning survive.
    let canonical_tool_results: Vec<&ToolResultBlock> = snapshot
        .history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|part| match part {
            ContentPart::ToolResult(block) => Some(block),
            _ => None,
        })
        .collect();
    assert_eq!(canonical_tool_results.len(), steps);
    for (step, block) in canonical_tool_results.iter().enumerate() {
        let expected = format!("verbose-output-step-{step}: {}", "x".repeat(2_000));
        let actual = block
            .content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(
            actual, expected,
            "canonical tool result for step {step} must remain unmutated"
        );
    }

    let canonical_reasonings: Vec<&str> = snapshot
        .history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|part| match part {
            ContentPart::Reasoning { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(canonical_reasonings.len(), steps);
    for (step, text) in canonical_reasonings.iter().enumerate() {
        let expected = format!("step-{step}-reasoning: {}", "r".repeat(1_200));
        assert_eq!(
            *text, expected,
            "canonical reasoning for step {step} must remain unmutated"
        );
    }
}

async fn divergence_loop(
    input_cap: u32,
) -> (
    Vec<Option<agent_runtime_core::event::RequestDivergence>>,
    usize,
) {
    use agent_runtime::harness::{TodoComponent, WriteTodosTool};
    let calls = [
        (
            "write_todos",
            json!({"items":[{"id":"a","text":"inspect","status":"in_progress"}]}),
        ),
        ("verbose_read", json!({"step":0})),
        (
            "write_todos",
            json!({"items":[{"id":"a","text":"inspect","status":"completed"}]}),
        ),
        ("write_todos", json!({"items":[]})),
        ("write_todos", json!({"items":[]})),
    ];
    let mut streams: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            let mut events = tool_call_fragments(0, &format!("call-{i}"), name, &args.to_string());
            events.push(ProviderStreamEvent::Finish {
                reason: FinishReason::ToolCalls,
            });
            ScriptedStream::new(events)
        })
        .collect();
    streams.push(ScriptedStream::new(vec![ProviderStreamEvent::Finish {
        reason: FinishReason::Stop,
    }]));
    let provider = Arc::new(FakeProvider::new(
        "fake",
        Capabilities::basic_streaming(),
        streams,
    ));
    let todos = Arc::new(TodoComponent::public());
    let runtime = RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(input_cap + 200, input_cap + 200, 200),
        ))
        .context_policy(ContextPolicy::new(RegistryRevision::new("ctx-1"), 200, 0))
        .compactor(StructuralCompactor::new(CompactionPolicy::new(
            RegistryRevision::new("compact-1"),
            input_cap,
            input_cap / 2,
        )))
        .provider(provider.clone())
        .approval(Arc::new(AllowAll))
        .tool(Arc::new(VerboseReadTool))
        .tool(Arc::new(WriteTodosTool::new()))
        .context_contributor(todos.clone())
        .tool_output_processor(todos)
        .system_prompt("Inspect the modules.")
        .build()
        .unwrap();
    let session = runtime.start_session(StartSession::new()).await.unwrap();
    let mut events = session.subscribe();
    session.run(UserInput::text("inspect")).await.unwrap();
    let mut reports = Vec::new();
    let mut revisions = 0;
    let mut compactions = 0;
    while let Some(event) = events.next().await {
        match event.payload {
            RuntimeEvent::CachePlanChanged {
                request_divergence, ..
            } => reports.push(request_divergence),
            RuntimeEvent::PlanUpdated { .. } => revisions += 1,
            RuntimeEvent::ContextCompacted { .. } => compactions += 1,
            RuntimeEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert_eq!(revisions, 4);
    assert!(
        serde_json::to_string(&session.snapshot().history)
            .unwrap()
            .contains(&"x".repeat(2_000))
    );
    if compactions > 0 {
        let requests = provider.requests();
        let bounded: Vec<_> = requests
            .iter()
            .map(|request| {
                request
                    .messages
                    .iter()
                    .flat_map(|message| &message.content)
                    .find_map(|part| {
                        let ContentPart::ToolResult(result) = part else {
                            return None;
                        };
                        let text = serde_json::to_string(&result.content).unwrap();
                        text.contains("[truncated by compaction]").then_some(text)
                    })
            })
            .collect();
        assert!(bounded[bounded.len() - 2].is_some());
        assert_eq!(bounded[bounded.len() - 2], bounded[bounded.len() - 1]);
    }
    assert_eq!(reports.len(), provider.requests().len());
    assert_eq!(reports.len(), calls.len() + 1);
    assert!(reports[0].is_none());
    (reports, compactions)
}

#[tokio::test]
async fn request_divergence_exposes_exchange_group_hash_changes() {
    use agent_runtime_core::event::RequestChangeKind;
    let (reports, compactions) = divergence_loop(10_000).await;
    assert_eq!(compactions, 0);
    for (index, report) in reports.iter().enumerate().skip(1) {
        let report = report
            .as_ref()
            .expect("every subsequent request has a predecessor");
        eprintln!("request {}: {report:?}", index + 1);
        assert_eq!(
            report.change_kind,
            RequestChangeKind::Appended,
            "request {} broke the provider prefix: {report:?}",
            index + 1
        );
        assert_eq!(report.shared_prefix_segments, report.previous_segment_count);
        assert!(report.shared_prefix_tokens > 0);
    }
}

#[tokio::test]
async fn compaction_divergence_reports_the_first_changed_segment() {
    use agent_runtime_core::event::RequestChangeKind;
    let (reports, compactions) = divergence_loop(900).await;
    assert_eq!(compactions, 1, "{reports:?}");
    let mut changes = 0;
    for (index, report) in reports.iter().enumerate().skip(1) {
        let report = report
            .as_ref()
            .expect("every subsequent request has a predecessor");
        eprintln!("request {}: {report:?}", index + 1);
        if report.change_kind == RequestChangeKind::Changed {
            changes += 1;
            assert_eq!(
                report.previous_fragment_kind.as_deref(),
                Some("tool_result"),
                "{report:?}"
            );
            assert_eq!(
                report.current_fragment_kind.as_deref(),
                Some("tool_result"),
                "{report:?}"
            );
            assert_eq!(report.previous_fragment_id, report.current_fragment_id);
            assert!(
                index + 1 < reports.len(),
                "must observe memo replay after compaction"
            );
        } else {
            assert_eq!(
                report.change_kind,
                RequestChangeKind::Appended,
                "request {} broke the provider prefix: {report:?}",
                index + 1
            );
        }
    }
    assert_eq!(
        changes, 1,
        "exactly one bounded tool-result change: {reports:?}"
    );
}
