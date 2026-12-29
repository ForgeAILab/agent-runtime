//! Exact-prefix regression tests. Compare what the provider received, not a cache hint.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_runtime::context::{CompactionPolicy, StructuralCompactor};
use agent_runtime::core::catalog::{ModelLimits, ResolvedModelProfile};
use agent_runtime::core::checkpoint::{CheckpointStore, TurnState};
use agent_runtime::core::store::SessionStore;
use agent_runtime::prelude::*;
use agent_runtime::provider::fake::{FakeProvider, ScriptedStream, tool_call_fragments};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::session_journal_equivalence::{Pair, identity};

#[derive(Debug)]
struct ExactPrefix(Arc<FakeProvider>);

#[async_trait]
impl Provider for ExactPrefix {
    fn loads_abilities_in_place(&self) -> bool {
        true
    }
    fn describe(&self) -> Vec<ModelDescriptor> {
        self.0.describe()
    }
    fn capabilities(&self, model: &ModelId) -> Option<Capabilities> {
        self.0.capabilities(model)
    }
    async fn stream(
        &self,
        request: ProviderRequest,
        ctx: ProviderCallContext,
    ) -> Result<ProviderStream, ProviderError> {
        self.0.stream(request, ctx).await
    }
}

fn script(rounds: Vec<ScriptedStream>) -> Arc<FakeProvider> {
    Arc::new(FakeProvider::new(
        "fake",
        Capabilities::basic_streaming(),
        rounds,
    ))
}

fn batch(calls: &[(&str, &str, Value)]) -> ScriptedStream {
    let mut events = Vec::new();
    for (index, (id, name, arguments)) in calls.iter().enumerate() {
        events.extend(tool_call_fragments(
            index as u32,
            id,
            name,
            &arguments.to_string(),
        ));
    }
    events.push(ProviderStreamEvent::Finish {
        reason: FinishReason::ToolCalls,
    });
    ScriptedStream::new(events)
}

fn activate(id: &str) -> ScriptedStream {
    batch(&[(id, "registry.activate", json!({"ids":[id]}))])
}

fn done() -> ScriptedStream {
    ScriptedStream::new(vec![
        ProviderStreamEvent::TextDelta {
            text: "done".into(),
        },
        ProviderStreamEvent::Finish {
            reason: FinishReason::Stop,
        },
    ])
}

fn wrapped(name: &str, args: Value) -> Value {
    json!({"id":format!("tool:{name}"), "arguments":args})
}

fn fetch() -> ScriptedStream {
    batch(&[(
        "fetch",
        "registry.call",
        wrapped("web_fetch", json!({"url":"example"})),
    )])
}

#[derive(Default, Debug)]
struct Probe {
    calls: Mutex<Vec<String>>,
    approvals: Mutex<Vec<ApprovalRequest>>,
    peer: Notify,
    deny: bool,
}

#[async_trait]
impl ApprovalPolicy for Probe {
    async fn decide(&self, request: &ApprovalRequest) -> ApprovalDecision {
        self.approvals.lock().unwrap().push(request.clone());
        if self.deny {
            ApprovalDecision::Deny {
                reason: "not today".into(),
            }
        } else {
            ApprovalDecision::Allow
        }
    }
}

#[derive(Debug)]
struct Sample(&'static str, Arc<Probe>);

fn schema() -> Value {
    json!({"type":"object","properties":{"url":{"type":"string"}},"required":["url"],"additionalProperties":false})
}

#[async_trait]
impl LegacyTool for Sample {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        if self.0 == "web_fetch" {
            "Look up a remote page."
        } else {
            "Check an address."
        }
    }
    fn input_schema(&self) -> Value {
        schema()
    }
    fn effects(&self) -> ToolEffects {
        if self.0 == "web_fetch" {
            ToolEffects::default().with_spawn()
        } else {
            ToolEffects::default()
        }
    }
    async fn invoke_legacy(
        &self,
        args: Value,
        _: &InvocationContext,
    ) -> Result<ToolOutcome, RuntimeError> {
        self.1.calls.lock().unwrap().push(self.0.to_owned());
        match args["url"].as_str().unwrap() {
            "wait" => tokio::time::timeout(Duration::from_secs(3), self.1.peer.notified())
                .await
                .expect("mixed calls must run concurrently"),
            "signal" => self.1.peer.notify_one(),
            "large" => return Ok(ToolOutcome::text("x".repeat(6000))),
            _ => {}
        }
        Ok(ToolOutcome::text(format!("ran {}", self.0)))
    }
}

fn builder(provider: Arc<dyn Provider>, probe: &Arc<Probe>) -> RuntimeBuilder {
    let mut builder = RuntimeBuilder::new(ModelId::new("fake"))
        .provider(provider)
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(128_000, 128_000, 4096),
        ))
        .system_prompt("Stable system prompt.")
        .live_ability_routing()
        .legacy_approval_authority()
        .approval(probe.clone())
        .emit_raw_tool_arguments(true)
        .scope_inputs(ScopeInputs::new().deny_id(RegistryId::tool("hidden")))
        .pinned_abilities([RegistryId::tool("native")])
        .ability(Arc::new(Skill::inline(
            "guide",
            "Guide",
            "Use the careful procedure.",
        )));
    for name in ["web_fetch", "web_search", "hidden", "native"] {
        builder = builder.tool(Arc::new(Sample(name, probe.clone())));
    }
    builder
}

fn exact(provider: &Arc<FakeProvider>, probe: &Arc<Probe>) -> RuntimeBuilder {
    builder(Arc::new(ExactPrefix(provider.clone())), probe)
}

fn assert_appended(requests: &[ProviderRequest]) {
    assert!(requests.len() > 1);
    for pair in requests.windows(2) {
        let mut next = pair[1].clone();
        assert!(next.messages.len() > pair[0].messages.len());
        // These planner-only message counts describe the full, untrimmed
        // history, not bytes sent on the Chat Completions wire.
        if let (Some(current), Some(previous)) = (&mut next.cache_boundary, &pair[0].cache_boundary)
        {
            current.stable_message_count = previous.stable_message_count;
            current.ephemeral_message_count = previous.ephemeral_message_count;
        }
        next.messages.truncate(pair[0].messages.len());
        assert_eq!(next, pair[0]);
    }
}

fn result<'a>(request: &'a ProviderRequest, id: &str) -> &'a ToolResultBlock {
    request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|part| match part {
            ContentPart::ToolResult(block) if block.call_id.as_str() == id => Some(block),
            _ => None,
        })
        .unwrap()
}

fn body<'a>(request: &'a ProviderRequest, id: &str) -> &'a str {
    result(request, id).content[0].as_text().unwrap()
}

fn json_result(request: &ProviderRequest, id: &str) -> Value {
    serde_json::from_str(body(request, id)).unwrap()
}

fn offers(request: &ProviderRequest, name: &str) -> bool {
    request.tools.iter().any(|tool| tool.name == name)
}

#[tokio::test]
async fn several_loads_keep_the_whole_prefix_and_mixed_calls_execute_in_parallel() {
    let inner = wrapped("web_search", json!(r#"{ "url": "wait" }"#));
    let provider = script(vec![
        done(),
        done(),
        activate("tool:web_fetch"),
        activate("skill:guide"),
        activate("tool:web_search"),
        batch(&[
            ("wrapped", "registry.call", inner.clone()),
            ("peer", "native", json!({"url":"signal"})),
        ]),
        done(),
    ]);
    let probe = Arc::new(Probe::default());
    let runtime = exact(&provider, &probe).build().unwrap();
    let session = runtime.start_session(StartSession::new()).await.unwrap();
    for input in ["start", "next", "web_fetch guide"] {
        session.run(UserInput::text(input)).await.unwrap();
    }
    let requests = provider.requests();
    assert_eq!(requests.len(), 7);
    assert_appended(&requests);
    assert!(offers(&requests[0], "registry.call"));
    assert!(!offers(&requests[0], "web_fetch"));
    let loaded = &json_result(&requests[3], "tool:web_fetch")["loaded"][0];
    assert_eq!(loaded["input_schema"], schema());
    assert_eq!(loaded["description"], "Look up a remote page.");
    assert_eq!(loaded["name"], "web_fetch");
    assert_eq!(
        json_result(&requests[4], "skill:guide")["loaded"][0]["instructions"],
        "Use the careful procedure."
    );
    let final_request = &requests[6];
    assert_eq!(body(final_request, "wrapped"), "ran web_search");
    assert_eq!(body(final_request, "peer"), "ran native");
    assert_eq!(probe.calls.lock().unwrap().len(), 2);
    let call = final_request
        .messages
        .iter()
        .flat_map(Message::tool_calls)
        .find(|call| call.id.as_str() == "wrapped")
        .unwrap();
    assert_eq!(call.name, "registry.call");
    assert_eq!(call.arguments, inner);
}

#[tokio::test]
async fn exact_or_unique_search_loads_but_an_ambiguous_search_never_stages() {
    for query in ["web_fetch", "remote"] {
        let provider = script(vec![
            batch(&[("many", "registry.search", json!({"query":"web"}))]),
            batch(&[
                (
                    "early",
                    "registry.call",
                    wrapped("web_fetch", json!({"url":"early"})),
                ),
                ("one", "registry.search", json!({"query":query})),
            ]),
            fetch(),
            done(),
        ]);
        let probe = Arc::new(Probe::default());
        let runtime = exact(&provider, &probe).build().unwrap();
        runtime
            .start_session(StartSession::new())
            .await
            .unwrap()
            .run(UserInput::text("start"))
            .await
            .unwrap();
        let requests = provider.requests();
        assert_appended(&requests);
        let many = json_result(&requests[1], "many");
        assert_eq!(many["cards"].as_array().unwrap().len(), 2);
        assert_eq!(many["staged"], json!([]));
        assert!(!many.to_string().contains("input_schema"));
        assert!(body(&requests[2], "early").contains("load it first"));
        assert_eq!(
            json_result(&requests[2], "one")["loaded"][0]["input_schema"],
            schema()
        );
        assert_eq!(body(&requests[3], "fetch"), "ran web_fetch");
        assert_eq!(*probe.calls.lock().unwrap(), ["web_fetch"]);
    }
}

#[tokio::test]
async fn validation_access_and_protected_names_fail_closed() {
    let args = json!({"url":"a"});
    let provider = script(vec![
        activate("tool:web_fetch"),
        batch(&[
            (
                "invalid",
                "registry.call",
                wrapped("web_fetch", json!({"url":42})),
            ),
            ("blocked", "registry.call", wrapped("hidden", args.clone())),
            ("missing", "registry.call", wrapped("absent", args.clone())),
            ("inactive", "registry.call", wrapped("web_search", args)),
            (
                "recursive",
                "registry.call",
                wrapped("registry.call", wrapped("web_fetch", json!({"url":"bad"}))),
            ),
            (
                "search",
                "registry.call",
                wrapped("registry.search", json!({})),
            ),
            (
                "activate",
                "registry.call",
                wrapped("registry.activate", json!({"ids":["tool:web_search"]})),
            ),
            ("direct", "web_fetch", json!({"url":"a"})),
        ]),
        done(),
    ]);
    let probe = Arc::new(Probe::default());
    let runtime = exact(&provider, &probe).build().unwrap();
    runtime
        .start_session(StartSession::new())
        .await
        .unwrap()
        .run(UserInput::text("start"))
        .await
        .unwrap();
    let requests = provider.requests();
    assert_appended(&requests);
    let next = &requests[2];
    for id in [
        "invalid",
        "blocked",
        "missing",
        "inactive",
        "recursive",
        "search",
        "activate",
        "direct",
    ] {
        assert!(result(next, id).is_error, "{id}");
    }
    assert!(body(next, "invalid").contains("url"));
    assert!(body(next, "inactive").contains("load it first"));
    assert_eq!(body(next, "missing"), body(next, "blocked"));
    assert!(probe.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn approval_and_events_see_the_target_but_history_keeps_the_string_envelope() {
    for deny in [false, true] {
        let envelope = json!(wrapped("web_fetch", json!({"url":"example"})).to_string());
        let provider = script(vec![
            activate("tool:web_fetch"),
            batch(&[("fetch", "registry.call", envelope.clone())]),
            done(),
        ]);
        let probe = Arc::new(Probe {
            deny,
            ..Default::default()
        });
        let stores = Pair::new(identity);
        let runtime = exact(&provider, &probe)
            .session_store(stores.native.clone())
            .checkpoint_store(stores.native.clone())
            .build()
            .unwrap();
        let session = runtime
            .start_session(StartSession::create(SessionId::new("approval"), Vec::new()))
            .await
            .unwrap();
        let mut events = session.subscribe();
        session.run(UserInput::text("start")).await.unwrap();
        let mut seen = (false, false);
        while let Some(event) = events.next().await {
            match event.payload {
                RuntimeEvent::ToolCallRequested {
                    call,
                    name,
                    arguments,
                    ..
                } if call.as_str() == "fetch" => {
                    assert_eq!(name, "web_fetch");
                    assert_eq!(arguments, Some(json!({"url":"example"})));
                    seen.0 = true;
                }
                RuntimeEvent::ToolCallCompleted {
                    call,
                    name,
                    is_error,
                } if call.as_str() == "fetch" => {
                    assert_eq!(name, "web_fetch");
                    assert_eq!(is_error, deny);
                    seen.1 = true;
                }
                RuntimeEvent::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(seen, (true, true));
        let approvals = probe.approvals.lock().unwrap();
        let action = approvals.last().unwrap().prepared();
        assert_eq!(action.tool(), "web_fetch");
        assert_eq!(action.arguments(), &json!({"url":"example"}));
        assert_eq!(probe.calls.lock().unwrap().len(), usize::from(!deny));
        let requests = provider.requests();
        assert_appended(&requests);
        let next = &requests[2];
        let call = next
            .messages
            .iter()
            .flat_map(Message::tool_calls)
            .last()
            .unwrap();
        assert_eq!(call.arguments, envelope);
        assert_eq!(call.name, "registry.call");
        assert_eq!(result(next, "fetch").is_error, deny);
    }
}

#[tokio::test]
async fn rebuilding_provider_still_advertises_new_tools_and_instructions() {
    let provider = script(vec![
        activate("tool:web_fetch"),
        activate("skill:guide"),
        done(),
    ]);
    let runtime = builder(provider.clone(), &Arc::default()).build().unwrap();
    runtime
        .start_session(StartSession::new())
        .await
        .unwrap()
        .run(UserInput::text("start"))
        .await
        .unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(!offers(&requests[0], "registry.call"));
    assert!(!offers(&requests[0], "web_fetch"));
    assert!(offers(&requests[1], "web_fetch"));
    let mut expected = requests[0].clone();
    expected.cache_boundary.as_mut().unwrap().stable_tool_count += 1;
    expected.tools.push(ToolSchema {
        name: "web_fetch".into(),
        description: "Look up a remote page.".into(),
        input_schema: schema(),
    });
    assert_appended(&[expected, requests[1].clone()]);
    assert_eq!(requests[1].tools, requests[2].tools);
    assert!(
        requests[2]
            .messages
            .iter()
            .any(|m| m.role == Role::System
                && m.joined_text().contains("Use the careful procedure."))
    );
    assert!(!body(&requests[2], "skill:guide").contains("careful procedure"));
}

fn persistent(builder: RuntimeBuilder, stores: &Pair) -> Runtime {
    builder
        .session_store(stores.legacy_sessions.clone())
        .checkpoint_store(stores.legacy_checkpoints.clone())
        .build()
        .unwrap()
}

#[tokio::test]
async fn a_new_process_preserves_the_prefix_until_a_profile_change() {
    let stores = Pair::new(identity);
    let id = SessionId::new("in-place-resume");
    let first = script(vec![
        activate("tool:web_fetch"),
        activate("skill:guide"),
        done(),
    ]);
    let second = script(vec![fetch(), done()]);
    let third = script(vec![done()]);
    {
        let runtime = persistent(exact(&first, &Arc::default()), &stores);
        let session = runtime
            .start_session(StartSession::create(id.clone(), Vec::new()))
            .await
            .unwrap();
        session.run(UserInput::text("start")).await.unwrap();
        session.shutdown().await.unwrap();
    }
    {
        let runtime = persistent(exact(&second, &Arc::default()), &stores);
        let session = runtime
            .start_session(StartSession::resume(id.clone()))
            .await
            .unwrap();
        session
            .run(UserInput::text("web_search guide"))
            .await
            .unwrap();
        session.shutdown().await.unwrap();
    }
    let mut requests = first.requests();
    requests.extend(second.requests());
    assert_appended(&requests);
    assert_eq!(body(&requests[4], "fetch"), "ran web_fetch");
    let runtime = persistent(
        exact(&third, &Arc::default()).model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(96_000, 96_000, 4096),
        )),
        &stores,
    );
    let session = runtime
        .start_session(StartSession::resume(id))
        .await
        .unwrap();
    session.run(UserInput::text("next")).await.unwrap();
    let rebuilt = &third.requests()[0];
    assert!(offers(rebuilt, "web_fetch"));
    assert!(
        rebuilt
            .messages
            .iter()
            .any(|m| m.role == Role::System
                && m.joined_text().contains("Use the careful procedure."))
    );
    assert!(
        rebuilt.messages[1..]
            .windows(requests[4].messages.len() - 1)
            .any(|messages| messages == &requests[4].messages[1..])
    );
    session.shutdown().await.unwrap();

    // After a switch to a rebuilding adapter, strict call/result pairing
    // must hold on its wire even though the recorded result names the tool.
    let fourth = script(vec![done()]);
    let runtime = persistent(builder(fourth.clone(), &Arc::default()), &stores);
    let session = runtime
        .start_session(StartSession::resume(SessionId::new("in-place-resume")))
        .await
        .unwrap();
    session.run(UserInput::text("again")).await.unwrap();
    let other = &fourth.requests()[0];
    assert!(offers(other, "web_fetch"));
    assert!(!offers(other, "registry.call"));
    assert_eq!(result(other, "fetch").name, "registry.call");
    assert!(
        session
            .history()
            .iter()
            .flat_map(|m| &m.content)
            .any(|part| {
                matches!(part, ContentPart::ToolResult(block)
            if block.call_id.as_str() == "fetch" && block.name == "web_fetch")
            })
    );
}

#[tokio::test]
async fn pre_change_session_without_prefix_freezes_the_restored_epoch() {
    let stores = Pair::new(identity);
    let id = SessionId::new("without-prefix");
    let first = script(vec![activate("tool:web_fetch"), done()]);
    let runtime = persistent(builder(first, &Arc::default()), &stores);
    let session = runtime
        .start_session(StartSession::create(id.clone(), Vec::new()))
        .await
        .unwrap();
    session.run(UserInput::text("start")).await.unwrap();
    session.shutdown().await.unwrap();
    let snapshot = stores.legacy_sessions.load(&id).await.unwrap().unwrap();
    assert!(
        snapshot.extension_state["runtime.core.live_abilities"]
            .value
            .get("prefix")
            .is_none()
    );
    let second = script(vec![activate("tool:web_search"), done()]);
    let runtime = persistent(exact(&second, &Arc::default()), &stores);
    runtime
        .start_session(StartSession::resume(id))
        .await
        .unwrap()
        .run(UserInput::text("next"))
        .await
        .unwrap();
    let requests = second.requests();
    assert!(offers(&requests[0], "web_fetch"));
    assert!(offers(&requests[0], "registry.call"));
    assert!(!offers(&requests[1], "web_search"));
    assert_appended(&requests);
}

#[tokio::test]
async fn restore_prepared_and_awaiting_approval_checkpoints_as_real_tool_calls() {
    let stores = Pair::new(identity);
    let provider = script(vec![activate("tool:web_fetch"), fetch(), done()]);
    let runtime = persistent(exact(&provider, &Arc::default()), &stores);
    let id = SessionId::new("crash");
    let session = runtime
        .start_session(StartSession::create(id.clone(), Vec::new()))
        .await
        .unwrap();
    session.run(UserInput::text("start")).await.unwrap();
    let requests = provider.requests();
    assert_appended(&requests);
    let log = stores.legacy_checkpoints.log.lock().unwrap().clone();
    // Cut the actual persistence log just before approval and just before
    // invocation. Never give the restarted runtime a later snapshot.
    for approval in [true, false] {
        let checkpoint = log
            .iter()
            .find(|cp| match &cp.state {
                TurnState::AwaitingApproval { source_calls, .. } if approval => {
                    source_calls[0].name == "web_fetch"
                }
                TurnState::ExecutingTools {
                    source_calls,
                    completed,
                    ..
                } if !approval => source_calls[0].name == "web_fetch" && completed.is_empty(),
                _ => false,
            })
            .expect("real target must be checkpointed");
        let restart = Pair::new(identity);
        restart
            .legacy_sessions
            .save(&checkpoint.snapshot)
            .await
            .unwrap();
        restart.legacy_checkpoints.save(checkpoint).await.unwrap();
        let probe = Arc::new(Probe::default());
        let next = script(vec![done()]);
        let runtime = persistent(exact(&next, &probe), &restart);
        let session = runtime
            .start_session(
                StartSession::resume(id.clone())
                    .with_checkpoint_recovery(CheckpointRecoveryPolicy::ResumeOrInterrupt),
            )
            .await
            .unwrap();
        // Startup schedules recovery on the session's turn queue.
        let mut events = session.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = events.next().await {
                if let RuntimeEvent::TurnCompleted { finish, .. } = event.payload {
                    assert_eq!(finish, TurnFinish::Completed);
                    return;
                }
            }
            panic!("resume did not complete");
        })
        .await
        .unwrap();
        let resumed = next.requests();
        assert_eq!(resumed.len(), 1);
        assert_appended(&[requests[1].clone(), resumed[0].clone()]);
        assert_eq!(result(&resumed[0], "fetch").name, "web_fetch");
        assert_eq!(
            resumed[0]
                .messages
                .iter()
                .flat_map(Message::tool_calls)
                .last()
                .unwrap()
                .name,
            "registry.call"
        );
        if approval {
            assert_eq!(
                probe.approvals.lock().unwrap()[0].prepared().tool(),
                "web_fetch"
            );
            assert_eq!(*probe.calls.lock().unwrap(), ["web_fetch"]);
            assert_eq!(requests[2], resumed[0]);
        } else {
            assert!(probe.calls.lock().unwrap().is_empty());
            assert!(body(&resumed[0], "fetch").contains("indeterminate tool outcome"));
        }
        session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn compaction_folds_tools_and_skills_in_the_first_rebuilt_request() {
    let mut rounds = vec![activate("tool:web_fetch"), activate("skill:guide")];
    for i in 0..4 {
        rounds.push(batch(&[(
            &format!("big{i}"),
            "native",
            json!({"url":"large"}),
        )]));
    }
    rounds.push(batch(&[("direct", "web_fetch", json!({"url":"example"}))]));
    rounds.push(done());
    let provider = script(rounds);
    let runtime = exact(&provider, &Arc::default())
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(5400, 5400, 200),
        ))
        .context_policy(
            ContextPolicy::new(RegistryRevision::new("context"), 200, 0)
                .with_capability_budget(2500),
        )
        .compactor(StructuralCompactor::new(CompactionPolicy::new(
            RegistryRevision::new("compact"),
            5000,
            4200,
        )))
        .build()
        .unwrap();
    runtime
        .start_session(StartSession::new())
        .await
        .unwrap()
        .run(UserInput::text("start"))
        .await
        .unwrap();
    let requests = provider.requests();
    let first_rebuild = requests
        .windows(2)
        .position(|pair| !pair[1].messages.starts_with(&pair[0].messages))
        .unwrap()
        + 1;
    assert_appended(&requests[..first_rebuild]);
    let rebuilt = &requests[first_rebuild];
    assert!(offers(rebuilt, "web_fetch"));
    assert!(
        rebuilt
            .messages
            .iter()
            .any(|m| m.role == Role::System
                && m.joined_text().contains("Use the careful procedure."))
    );
    assert!(
        serde_json::to_string(&rebuilt.messages)
            .unwrap()
            .contains("[truncated by compaction]")
            || rebuilt.messages.len() < requests[first_rebuild - 1].messages.len() + 2
    );
    assert_eq!(body(requests.last().unwrap(), "direct"), "ran web_fetch");
}

#[tokio::test]
async fn a_load_after_compaction_appends_again() {
    let large = |id: &str| batch(&[(id, "native", json!({"url":"large"}))]);
    let provider = script(vec![
        large("big0"),
        large("big1"),
        large("big2"),
        large("big3"),
        activate("tool:web_fetch"),
        fetch(),
        done(),
    ]);
    let runtime = exact(&provider, &Arc::default())
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(5400, 5400, 200),
        ))
        .context_policy(
            ContextPolicy::new(RegistryRevision::new("context"), 200, 0)
                .with_capability_budget(2500),
        )
        .compactor(StructuralCompactor::new(CompactionPolicy::new(
            RegistryRevision::new("compact"),
            5000,
            3000,
        )))
        .build()
        .unwrap();
    runtime
        .start_session(StartSession::new())
        .await
        .unwrap()
        .run(UserInput::text("start"))
        .await
        .unwrap();
    let requests = provider.requests();
    let rebuilt = requests
        .windows(2)
        .rposition(|pair| !pair[1].messages.starts_with(&pair[0].messages))
        .expect("the large results are compacted")
        + 1;
    let loaded = requests
        .iter()
        .position(|request| {
            request.messages.iter().any(|message| {
                message.content.iter().any(|part| {
                    matches!(part, ContentPart::ToolResult(block)
                        if block.call_id.as_str() == "tool:web_fetch")
                })
            })
        })
        .unwrap();
    assert!(rebuilt < loaded, "the load must follow the compaction");
    // An old compaction that is only replayed must not fold the new load.
    assert_appended(&requests[rebuilt..]);
    assert!(!offers(requests.last().unwrap(), "web_fetch"));
    assert_eq!(body(requests.last().unwrap(), "fetch"), "ran web_fetch");
}
