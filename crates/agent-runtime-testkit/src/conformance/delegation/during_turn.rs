//! Exercise the provider boundary itself, including exact pre/post crash images.
use super::*;
use crate::{InMemoryCheckpointStore, InMemorySessionStore, RecordingObserver};
use agent_runtime::delegation::CHILD_OUTCOME_CURSOR_NAMESPACE;
use agent_runtime::registry::RegistryRevision;
use agent_runtime_core::content::{
    CHILD_COMPLETION_SOURCE_KIND, InternalTurnInput, InternalTurnSensitivity, InternalTurnSource,
    Message, Role, ToolCall, ToolResultBlock,
};
use agent_runtime_core::ids::{ChildId, ToolCallId};

const PROMPT: &str = "keep working";

#[derive(Default, Debug)]
struct Probe {
    entered: Notify,
    release: Notify,
    fetch: Mutex<Option<(DelegationCoordinator, ChildTaskOutcome)>>,
}

#[async_trait]
impl LegacyTool for Probe {
    fn name(&self) -> &str {
        "probe"
    }
    fn description(&self) -> &str {
        "Check work"
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn effects(&self) -> ToolEffects {
        ToolEffects::default()
    }
    async fn invoke_legacy(
        &self,
        args: Value,
        ctx: &InvocationContext,
    ) -> Result<ToolOutcome, RuntimeError> {
        if args["wait"] == true {
            self.entered.notify_one();
            tokio::select! {
                _ = self.release.notified() => (),
                _ = ctx.cancel.cancelled() => return Err(RuntimeError::cancelled("stopped")),
            }
        }
        if let Some((coordinator, outcome)) = self.fetch.lock().unwrap().take() {
            coordinator.acknowledge_task_outcome_on_tool_result(
                ctx.turn.as_ref().unwrap(),
                &ctx.call_id,
                &outcome,
            )?;
            let ChildTaskOutcome::Completed { result, .. } = outcome else {
                panic!()
            };
            return Ok(ToolOutcome::text(result.text));
        }
        Ok(ToolOutcome::text(if args["large"] == true {
            "x".repeat(3000)
        } else {
            "checked".into()
        }))
    }
}

fn call(id: &str, args: Value) -> ScriptedStream {
    let mut events = tool_call_fragments(0, id, "probe", &args.to_string());
    events.push(ProviderStreamEvent::Finish {
        reason: FinishReason::ToolCalls,
    });
    ScriptedStream::new(events)
}
fn answer() -> ScriptedStream {
    text_child_script("done").pop().unwrap()
}
fn provider(streams: Vec<ScriptedStream>) -> Arc<FakeProvider> {
    Arc::new(FakeProvider::new(
        "fake",
        Capabilities::basic_streaming(),
        streams,
    ))
}
fn builder(provider: Arc<dyn Provider>, tool: Arc<Probe>) -> RuntimeBuilder {
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(provider)
        .tool(tool)
        .security_check(
            Arc::new(AllowAllCheck {
                id: SecurityCheckId::new("allow-delegation"),
                revision: SecurityCheckRevision::new("v1"),
            }),
            SecurityCheckMode::Authoritative,
            PermissionSet::single(Permission::other(DELEGATION_PERMISSION.to_string())),
            ActionClass::new("delegation"),
        )
}
fn enabled() -> DelegationConfig {
    DelegationConfig {
        deliver_during_turn: true,
        ..Default::default()
    }
}
async fn spawn(coordinator: &DelegationCoordinator) -> ChildId {
    let SpawnOutcome::Spawned { child, .. } = coordinator.spawn(child_spec("check")).await.unwrap()
    else {
        panic!()
    };
    child
}
async fn finish_child(coordinator: &DelegationCoordinator) -> ChildTaskOutcome {
    let child = spawn(coordinator).await;
    coordinator.wait_task_outcome(&child).await.unwrap()
}
async fn idle(
    parent: &SessionHandle,
    coordinator: &DelegationCoordinator,
) -> ChildCompletionAdmission {
    coordinator
        .try_admit_child_completion_if_idle(ChildCompletionAdmissionRequest::new(
            parent.id().clone(),
            coordinator.child_outcome_cursor(),
        ))
        .await
        .unwrap()
}
fn delivery(source: &str, lines: &str) -> Message {
    let input = InternalTurnInput::new(
        format!("Protected delegated child outcomes:\n{lines}"),
        InternalTurnSource {
            kind: CHILD_COMPLETION_SOURCE_KIND.into(),
            id: source.into(),
            revision: RegistryRevision::new("delegation-child-completion-1"),
            sensitivity: InternalTurnSensitivity::Sensitive,
            goal: None,
        },
    )
    .unwrap();
    Message::system(serde_json::to_string(&input).unwrap())
}
fn completed(child: &ChildId, text: &str) -> String {
    format!("- child {child} completed:\n{text}\n")
}
fn exchange(id: &str, arguments: Value, output: &str) -> [Message; 2] {
    let id = ToolCallId::new(id);
    [
        Message::assistant(vec![ContentPart::ToolCall(ToolCall {
            id: id.clone(),
            name: "probe".into(),
            arguments,
        })]),
        Message::tool_result(ToolResultBlock {
            call_id: id,
            name: "probe".into(),
            content: vec![ContentPart::text(output)],
            is_error: false,
        }),
    ]
}

/// Check all messages and options, not just that the last string occurs.
/// The rolling cache breakpoint follows the growing non-system conversation.
fn assert_request(base: &ProviderRequest, actual: &ProviderRequest, messages: Vec<Message>) {
    let mut expected = base.clone();
    expected.messages = messages;
    if let Some(boundary) = &mut expected.cache_boundary {
        let count = expected
            .messages
            .iter()
            .filter(|m| m.role != Role::System)
            .count() as u32;
        boundary.ephemeral_message_count = if count >= 2 { count } else { 0 };
    }
    assert_eq!(*actual, expected);
}

#[tokio::test]
async fn children_finish_in_reverse_while_a_tool_runs() {
    let probe = Arc::new(Probe::default());
    let wait = json!({"wait":true});
    let model = provider(vec![
        call("one", wait.clone()),
        call("two", json!({})),
        answer(),
    ]);
    let observer = RecordingObserver::shared();
    let parent = builder(model.clone(), probe.clone())
        .observer(observer.clone())
        .build()
        .unwrap()
        .start_session(StartSession::new())
        .await
        .unwrap();
    let child_gate = Arc::new(Probe::default());
    let factory = ScriptedChildFactory::new(vec![
        vec![call("slow", wait.clone()), answer()],
        text_child_script("fast"),
    ])
    .with_tools(vec![child_gate.clone()]);
    let coordinator = DelegationCoordinator::new(&parent, Arc::new(factory), enabled()).unwrap();
    let cursor = coordinator.child_outcome_cursor();
    let turn = parent.send(UserInput::text(PROMPT)).unwrap();
    probe.entered.notified().await;
    let first = spawn(&coordinator).await;
    child_gate.entered.notified().await;
    let second = finish_child(&coordinator).await;
    child_gate.release.notify_one();
    let slow = coordinator.wait_task_outcome(&first).await.unwrap();
    assert_eq!(
        coordinator.take_ready_task_outcomes(),
        [slow.clone(), second.clone()]
    );
    assert!(matches!(
        idle(&parent, &coordinator).await,
        ChildCompletionAdmission::Busy
    ));
    probe.release.notify_one();
    turn.completed().await;
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let mut messages = vec![Message::user(PROMPT)];
    assert_request(&requests[0], &requests[0], messages.clone());
    messages.extend(exchange("one", wait, "checked"));
    messages.push(delivery(
        "step-1",
        &(completed(&first, "done") + &completed(second.child(), "fast")),
    ));
    assert_request(&requests[0], &requests[1], messages.clone());
    messages.extend(exchange("two", json!({}), "checked"));
    assert_request(&requests[0], &requests[2], messages.clone());
    messages.push(Message::assistant(vec![ContentPart::text("done")]));
    assert_eq!(parent.snapshot().history, messages);
    assert_eq!(coordinator.child_outcome_cursor(), cursor);
    assert_eq!(coordinator.task_outcome(&first).unwrap(), Some(slow));
    assert!(coordinator.take_ready_task_outcomes().is_empty());
    assert!(matches!(
        idle(&parent, &coordinator).await,
        ChildCompletionAdmission::Conflict { .. }
    ));
    let events: Vec<_> = observer
        .events()
        .into_iter()
        .filter_map(|envelope| match envelope.payload {
            RuntimeEvent::ChildOutcomesDelivered { children } => Some((envelope.turn, children)),
            _ => None,
        })
        .collect();
    assert_eq!(
        events,
        [(Some(turn.id().clone()), vec![first, second.child().clone()])]
    );
}

#[tokio::test]
async fn default_and_interrupted_turns_leave_the_outcome_for_idle_admission() {
    for interrupt in [false, true] {
        let wait = json!({"wait":true});
        let probe = Arc::new(Probe::default());
        let model = provider(vec![call("one", wait.clone()), answer(), answer()]);
        let parent = builder(model.clone(), probe.clone())
            .build()
            .unwrap()
            .start_session(StartSession::new())
            .await
            .unwrap();
        let coordinator = DelegationCoordinator::new(
            &parent,
            Arc::new(ScriptedChildFactory::new(vec![text_child_script("pong")])),
            if interrupt {
                enabled()
            } else {
                Default::default()
            },
        )
        .unwrap();
        let turn = parent.send(UserInput::text(PROMPT)).unwrap();
        probe.entered.notified().await;
        let outcome = finish_child(&coordinator).await;
        if interrupt {
            turn.interrupt(CancelReason::UserRequested);
        } else {
            probe.release.notify_one();
        }
        turn.completed().await;
        assert_eq!(
            coordinator.take_ready_task_outcomes().as_slice(),
            std::slice::from_ref(&outcome)
        );
        let requests = model.requests();
        assert_eq!(requests.len(), if interrupt { 1 } else { 2 });
        let mut messages = vec![Message::user(PROMPT)];
        assert_request(&requests[0], &requests[0], messages.clone());
        if !interrupt {
            messages.extend(exchange("one", wait, "checked"));
            assert_request(&requests[0], &requests[1], messages);
        }
        assert_idle_delivery(&parent, &coordinator, &model, &outcome).await;
    }
}

async fn assert_idle_delivery(
    parent: &SessionHandle,
    coordinator: &DelegationCoordinator,
    model: &FakeProvider,
    outcome: &ChildTaskOutcome,
) {
    let mut history = parent.snapshot().history;
    let count = model.requests().len();
    let ChildCompletionAdmission::Accepted { turn, .. } = idle(parent, coordinator).await else {
        panic!("expected idle admission")
    };
    turn.completed().await;
    history.push(delivery("cursor-1", &completed(outcome.child(), "pong")));
    let requests = model.requests();
    assert_eq!(requests.len(), count + 1);
    assert_eq!(requests[count].messages, history);
    assert_eq!(requests[count].tools, requests[0].tools);
    assert!(coordinator.take_ready_task_outcomes().is_empty());
}

/// Pause a real write *before* it lands, so an ordinary save and the idle
/// worker can race a chosen delivery without observing an uncommitted suffix.
#[derive(Debug, Default)]
struct Fence {
    store: InMemoryCheckpointStore,
    final_response: bool,
    entered: Notify,
    release: Notify,
    paused: AtomicBool,
}
#[async_trait]
impl CheckpointStore for Fence {
    async fn load_latest(&self, id: &SessionId) -> Result<Option<TurnCheckpoint>, RuntimeError> {
        self.store.load_latest(id).await
    }
    async fn save(&self, checkpoint: &TurnCheckpoint) -> Result<(), RuntimeError> {
        let pause = if self.final_response {
            matches!(checkpoint.state, TurnState::ModelResponseReady { .. })
        } else {
            matches!(checkpoint.state, TurnState::Planning { step: 1 })
        };
        if pause && !self.paused.swap(true, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.store.save(checkpoint).await
    }
}

#[tokio::test]
async fn final_answer_does_not_open_a_boundary() {
    let fence = Arc::new(Fence {
        final_response: true,
        ..Default::default()
    });
    let model = provider(vec![answer(), answer()]);
    let parent = builder(model.clone(), Arc::default())
        .checkpoint_store(fence.clone())
        .session_store(Arc::new(InMemorySessionStore::new()))
        .build()
        .unwrap()
        .start_session(StartSession::new())
        .await
        .unwrap();
    let coordinator = DelegationCoordinator::new(
        &parent,
        Arc::new(ScriptedChildFactory::new(vec![text_child_script("pong")])),
        enabled(),
    )
    .unwrap();
    let turn = parent.send(UserInput::text(PROMPT)).unwrap();
    fence.entered.notified().await;
    let outcome = finish_child(&coordinator).await;
    fence.release.notify_one();
    turn.completed().await;
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    assert_request(&requests[0], &requests[0], vec![Message::user(PROMPT)]);
    assert_eq!(
        parent.history(),
        [
            Message::user(PROMPT),
            Message::assistant(vec![ContentPart::text("done")])
        ]
    );
    assert_idle_delivery(&parent, &coordinator, &model, &outcome).await;
}

#[tokio::test]
async fn checkpoint_and_tool_acknowledgement_are_crash_atomic() {
    for fetch in [false, true] {
        let sessions = Arc::new(InMemorySessionStore::new());
        let fence = Arc::new(Fence::default());
        let probe = Arc::new(Probe::default());
        let model = provider(vec![call("one", json!({})), answer()]);
        let parent = builder(model.clone(), probe.clone())
            .session_store(sessions.clone())
            .checkpoint_store(fence.clone())
            .build()
            .unwrap()
            .start_session(StartSession::new())
            .await
            .unwrap();
        let factory = Arc::new(
            ScriptedChildFactory::new(vec![text_child_script("pong")])
                .with_durable_stores(sessions.clone(), Arc::new(InMemoryCheckpointStore::new())),
        );
        let coordinator = DelegationCoordinator::new(&parent, factory.clone(), enabled()).unwrap();
        let outcome = finish_child(&coordinator).await;
        let mut messages = vec![Message::user(PROMPT)];
        messages.extend(exchange(
            "one",
            json!({}),
            if fetch { "pong" } else { "checked" },
        ));
        if fetch {
            *probe.fetch.lock().unwrap() = Some((coordinator.clone(), outcome.clone()));
        } else {
            messages.push(delivery("step-1", &completed(outcome.child(), "pong")));
        }
        let turn = parent.send(UserInput::text(PROMPT)).unwrap();
        fence.entered.notified().await;
        parent.persist().await.unwrap();
        let ordinary = sessions.load(parent.id()).await.unwrap().unwrap();
        if !fetch {
            assert_eq!(ordinary.history, messages[..3]);
            assert_eq!(
                coordinator.take_ready_task_outcomes().as_slice(),
                std::slice::from_ref(&outcome)
            );
            assert!(matches!(
                idle(&parent, &coordinator).await,
                ChildCompletionAdmission::Busy
            ));
        }
        fence.release.notify_one();
        turn.completed().await;
        assert_eq!(model.requests().len(), 2);
        assert_request(&model.requests()[0], &model.requests()[1], messages.clone());
        let saved = fence.store.history(parent.id());
        let committed = saved.iter().position(|checkpoint| if fetch {
            matches!(&checkpoint.state,TurnState::ExecutingTools {completed,..} if !completed.is_empty())
        } else { matches!(checkpoint.state,TurnState::Planning { step: 1 }) }).unwrap();
        let before = &saved[committed - 1];
        let after = &saved[committed];
        assert_eq!(before.snapshot.history, messages[..messages.len() - 1]);
        assert_eq!(after.snapshot.history, messages);
        for (checkpoint, ready) in [(before, 1), (after, 0)] {
            let state = &checkpoint.snapshot.extension_state[CHILD_OUTCOME_CURSOR_NAMESPACE].value;
            assert_eq!(state["ready"].as_array().unwrap().len(), ready);
            assert_eq!(state["cursor"]["revision"], 0);
            let resumed_sessions = Arc::new(InMemorySessionStore::new());
            // The ordinary mirror still lags the protected checkpoint.
            resumed_sessions.seed(if fetch {
                before.snapshot.clone()
            } else {
                ordinary.clone()
            });
            let protected = Arc::new(InMemoryCheckpointStore::new());
            protected
                .seed(serde_json::from_slice(&serde_json::to_vec(checkpoint).unwrap()).unwrap())
                .unwrap();
            let resumed_model = provider(vec![answer()]);
            let observer = RecordingObserver::shared();
            let session = builder(resumed_model.clone(), Arc::default())
                .observer(observer.clone())
                .session_store(resumed_sessions)
                .checkpoint_store(protected.clone())
                .build()
                .unwrap()
                .start_session(StartSession::resume(parent.id().clone()))
                .await
                .unwrap();
            // Deliberately let recovery finish before rebinding delegation.
            tokio::time::timeout(Duration::from_secs(10), async {
                while !protected
                    .load_latest(parent.id())
                    .await
                    .unwrap()
                    .unwrap()
                    .state
                    .is_terminal()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(resumed_model.requests(), model.requests()[1..]);
            assert_eq!(session.history(), parent.history());
            let restored =
                DelegationCoordinator::new(&session, factory.clone(), enabled()).unwrap();
            assert_eq!(
                restored.task_outcome(outcome.child()).unwrap().as_ref(),
                Some(&outcome)
            );
            assert!(restored.take_ready_task_outcomes().is_empty());
            assert!(matches!(
                idle(&session, &restored).await,
                ChildCompletionAdmission::Conflict { .. }
            ));
            let deliveries = observer
                .payloads()
                .into_iter()
                .filter(|event| matches!(event, RuntimeEvent::ChildOutcomesDelivered { .. }))
                .count();
            assert_eq!(deliveries, usize::from(!fetch));
        }
    }
}

#[tokio::test]
async fn a_child_arriving_during_the_commit_joins_the_next_batch() {
    let fence = Arc::new(Fence::default());
    let model = provider(vec![
        call("one", json!({})),
        call("two", json!({})),
        answer(),
    ]);
    let parent = builder(model.clone(), Arc::default())
        .checkpoint_store(fence.clone())
        .session_store(Arc::new(InMemorySessionStore::new()))
        .build()
        .unwrap()
        .start_session(StartSession::new())
        .await
        .unwrap();
    let coordinator = DelegationCoordinator::new(
        &parent,
        Arc::new(ScriptedChildFactory::new(vec![
            text_child_script("first"),
            text_child_script("late"),
        ])),
        enabled(),
    )
    .unwrap();
    let first = finish_child(&coordinator).await;
    let turn = parent.send(UserInput::text(PROMPT)).unwrap();
    fence.entered.notified().await;
    let late = finish_child(&coordinator).await;
    fence.release.notify_one();
    turn.completed().await;
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let mut messages = vec![Message::user(PROMPT)];
    for (step, call, outcome, text) in [(1, "one", first, "first"), (2, "two", late, "late")] {
        messages.extend(exchange(call, json!({}), "checked"));
        messages.push(delivery(
            &format!("step-{step}"),
            &completed(outcome.child(), text),
        ));
        assert_request(&requests[0], &requests[step], messages.clone());
    }
    assert!(coordinator.take_ready_task_outcomes().is_empty());
}

#[tokio::test]
async fn budgeted_delivery_includes_the_parent_reference_and_a_stopped_outcome() {
    let model = provider(vec![call("one", json!({})), answer()]);
    let parent = builder(model.clone(), Arc::default())
        .build()
        .unwrap()
        .start_session(StartSession::new())
        .await
        .unwrap();
    let text = "a".repeat(1024) + &"z".repeat(800);
    let store = Arc::new(DelegationArtifactStore::default());
    let factory = ScriptedChildFactory::new(vec![
        text_child_script(&text),
        vec![ScriptedStream::new(vec![
            ProviderStreamEvent::TextDelta {
                text: "not a result".into(),
            },
            ProviderStreamEvent::Finish {
                reason: FinishReason::Length,
            },
        ])],
    ])
    .with_artifact_store(store.clone());
    let coordinator = DelegationCoordinator::new(
        &parent,
        Arc::new(factory),
        DelegationConfig {
            delivery_inline_bytes: 1024,
            ..enabled()
        },
    )
    .unwrap();
    let long = finish_child(&coordinator).await;
    let stopped = finish_child(&coordinator).await;
    let ChildTaskOutcome::Completed { child, result } = &long else {
        panic!()
    };
    let reference = result.reply.as_ref().unwrap();
    assert_eq!(reference.provenance.session, *parent.id());
    assert_eq!(
        store.state.lock().unwrap().values[&reference.id].1,
        text.as_bytes()
    );
    let ChildTaskOutcome::LimitReached { child: limited, .. } = &stopped else {
        panic!()
    };
    let status = coordinator.status(limited).unwrap();
    parent.run(UserInput::text(PROMPT)).await.unwrap();
    let lines = format!(
        "- child {child} completed; its 1824-byte reply is stored as artifact {} (read it with artifact.read). It begins:\n{}\n[…]\n\
        - child {limited} stopped at its output limit (its last response was too long and was discarded) before finishing its task. It gave no final \
        answer, and nothing it said in that task is a result. It is still available: \
        if it has turns left, a follow-up can continue the work (in smaller steps \
        if the limit was output), or read its transcript to see what it did.\n",
        reference.id,
        &text[..1024]
    );
    let mut messages = vec![Message::user(PROMPT)];
    messages.extend(exchange("one", json!({}), "checked"));
    messages.push(delivery("step-1", &lines));
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_request(&requests[0], &requests[1], messages);
    assert_eq!(coordinator.status(limited).unwrap(), status);
    assert_eq!(
        coordinator.task_outcome(limited).unwrap().as_ref(),
        Some(&stopped)
    );
    assert!(coordinator.take_ready_task_outcomes().is_empty());
}

#[tokio::test]
async fn compaction_after_delivery_and_a_second_delivery_replay_the_bounded_prefix() {
    use agent_runtime::context::{CompactionPolicy, ContextPolicy, StructuralCompactor};
    let probe = Arc::new(Probe::default());
    let large = json!({"large":true});
    let wait = json!({"wait":true});
    let model = provider(vec![
        call("one", large.clone()),
        call("two", large.clone()),
        call("three", large),
        call("four", wait.clone()),
        answer(),
    ]);
    let parent = builder(model.clone(), probe.clone())
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(2520, 2520, 200),
        ))
        .context_policy(ContextPolicy::new(RegistryRevision::new("ctx"), 200, 0))
        .compactor(StructuralCompactor::new(CompactionPolicy::new(
            RegistryRevision::new("compact"),
            2000,
            1800,
        )))
        .build()
        .unwrap()
        .start_session(StartSession::new())
        .await
        .unwrap();
    let coordinator = DelegationCoordinator::new(
        &parent,
        Arc::new(ScriptedChildFactory::new(vec![
            text_child_script("first"),
            text_child_script("second"),
        ])),
        enabled(),
    )
    .unwrap();
    let first = finish_child(&coordinator).await;
    let turn = parent.send(UserInput::text(PROMPT)).unwrap();
    tokio::time::timeout(Duration::from_secs(5), probe.entered.notified())
        .await
        .unwrap();
    let second = finish_child(&coordinator).await;
    probe.release.notify_one();
    turn.completed().await;
    let requests = model.requests();
    assert_eq!(requests.len(), 5);
    let first_message = delivery("step-1", &completed(first.child(), "first"));
    for request in &requests[1..] {
        assert_eq!(
            request
                .messages
                .iter()
                .filter(|m| **m == first_message)
                .count(),
            1
        );
    }
    let mut bounded = requests[3].messages.clone();
    assert!(
        serde_json::to_string(&bounded)
            .unwrap()
            .contains("[truncated by compaction]")
            || bounded.len() < 8
    );
    assert_eq!(parent.history()[3], first_message);
    assert!(
        serde_json::to_string(&parent.history()[2])
            .unwrap()
            .contains(&"x".repeat(3000))
    );
    bounded.extend(exchange("four", wait, "checked"));
    bounded.push(delivery("step-4", &completed(second.child(), "second")));
    assert_request(&requests[3], &requests[4], bounded);
}

mod chat {
    use super::*;
    use agent_runtime::context::{
        CacheClass, ContextFragment, ContextLane, ContextPosition, FragmentContent, FragmentKind,
        FragmentSource, ProviderCacheCapability, Sensitivity,
    };
    use agent_runtime::harness::{
        ComponentDescriptor, ContextContributor, ContextPatch, ContextView,
    };
    use agent_runtime::provider::openai::{OpenAiConfig, OpenAiProvider};
    use agent_runtime::provider::transport::{ByteStream, HttpRequest, HttpTransport};
    use agent_runtime_core::provider::{
        CacheEndpointIdentity, PromptCacheControl, ProviderCacheContract,
    };

    #[derive(Clone, Debug, Default)]
    struct Chat(Arc<Mutex<Vec<Value>>>);
    #[async_trait]
    impl HttpTransport for Chat {
        async fn post_stream(&self, request: HttpRequest) -> Result<ByteStream, ProviderError> {
            let mut bodies = self.0.lock().unwrap();
            bodies.push(serde_json::from_slice(&request.body).unwrap());
            let n = bodies.len();
            let (delta, finish) = if n <= 2 {
                (
                    json!({"reasoning_content":format!("thought-{n}"),"tool_calls":[{"index":0,"id":format!("call-{n}"),"type":"function","function":{"name":"probe","arguments":"{}"}}]}),
                    "tool_calls",
                )
            } else {
                (json!({"content":"done"}), "stop")
            };
            let choice = json!({"choices":[{"delta":delta,"finish_reason":finish}]});
            let body = format!("data: {choice}\n\ndata: [DONE]\n\n");
            Ok(Box::pin(futures_util::stream::iter([
                Ok(body.into_bytes()),
            ])))
        }
    }
    /// A new public closing note on each request, including the request
    /// whose history ends in a sensitive delivery. Neither may move later.
    #[derive(Debug)]
    struct Notice;
    #[async_trait]
    impl ContextContributor for Notice {
        fn descriptor(&self) -> ComponentDescriptor {
            ComponentDescriptor::new("test.notice", RegistryRevision::new("notice-1"))
        }
        async fn contribute(&self, view: &ContextView) -> Result<ContextPatch, RuntimeError> {
            let notice = format!("note-{}", view.history.len());
            Ok(ContextPatch::new(vec![
                ContextFragment::new(
                    "test.notice",
                    FragmentKind::Continuation,
                    FragmentSource::Host,
                    RegistryRevision::from_content(&notice),
                    FragmentContent::Text(notice),
                )
                .with_position(ContextPosition::new(ContextLane::TailContext, 0))
                .with_cache_class(CacheClass::Ephemeral)
                .with_sensitivity(Sensitivity::Public),
            ]))
        }
    }
    #[tokio::test]
    async fn chat_completions_extends_the_entire_wire_prefix_including_notes_and_reasoning() {
        let chat = Chat::default();
        let model = OpenAiProvider::new(
            chat.clone(),
            OpenAiConfig::new("https://fixture.test/v1", "fake").without_prior_reasoning(),
        );
        let parent = builder(Arc::new(model), Arc::default())
            .context_contributor(Arc::new(Notice))
            .cache_endpoint_identity(CacheEndpointIdentity::from_opaque(
                "fixture",
                RegistryRevision::new("endpoint-1"),
            ))
            .cache_capability(ProviderCacheCapability::from_contract(
                RegistryRevision::new("cache-1"),
                "fake",
                ProviderCacheContract::from_control(PromptCacheControl::Implicit),
            ))
            .build()
            .unwrap()
            .start_session(StartSession::new())
            .await
            .unwrap();
        let coordinator = DelegationCoordinator::new(
            &parent,
            Arc::new(ScriptedChildFactory::new(vec![text_child_script("pong")])),
            enabled(),
        )
        .unwrap();
        let outcome = finish_child(&coordinator).await;
        parent.run(UserInput::text(PROMPT)).await.unwrap();
        let requests = chat.0.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let mut expected = requests[0].clone();
        let mut messages = vec![
            json!({"role":"user","content":PROMPT}),
            json!({"role":"system","content":"note-1"}),
        ];
        for (index, request) in requests.iter().enumerate() {
            if index > 0 {
                messages.push(json!({"role":"assistant","content":"","reasoning_content":format!("thought-{index}"),"tool_calls":[{"id":format!("call-{index}"),"type":"function","function":{"name":"probe","arguments":"{}"}}]}));
                messages.push(json!({"role":"tool","tool_call_id":format!("call-{index}"),"content":"checked"}));
                if index == 1 {
                    messages.push(json!({"role":"system","content":delivery("step-1",&completed(outcome.child(),"pong")).joined_text()}));
                }
                messages.push(json!({"role":"system","content":format!("note-{}",2+index*2)}));
            }
            expected["messages"] = json!(messages);
            assert_eq!(request, &expected, "wire request {index}");
        }
    }
}

#[tokio::test]
async fn a_native_internal_turn_keeps_its_input_and_only_appends_unacknowledged_results() {
    let stores = NativeDurableStores::new("during-turn");
    let probe = Arc::new(Probe::default());
    let wait = json!({"wait":true});
    let model = provider(vec![answer(), call("fetch", wait.clone()), answer()]);
    let runtime = builder(model.clone(), probe.clone())
        .session_store(stores.clone())
        .checkpoint_store(stores.clone())
        .build()
        .unwrap();
    let id = SessionId::new("native-parent");
    let parent = runtime
        .start_session(StartSession::create(id.clone(), vec![]))
        .await
        .unwrap();
    let factory = Arc::new(
        ScriptedChildFactory::new(vec![
            text_child_script("one"),
            text_child_script("two"),
            text_child_script("three"),
        ])
        .with_durable_stores(stores.clone(), stores.clone()),
    );
    let coordinator = DelegationCoordinator::new(&parent, factory.clone(), enabled()).unwrap();
    parent.run(UserInput::text(PROMPT)).await.unwrap();
    let first = finish_child(&coordinator).await;
    let ChildCompletionAdmission::Accepted { turn, .. } = idle(&parent, &coordinator).await else {
        panic!()
    };
    probe.entered.notified().await;
    let second = finish_child(&coordinator).await;
    let third = finish_child(&coordinator).await;
    *probe.fetch.lock().unwrap() = Some((coordinator.clone(), second));
    probe.release.notify_one();
    turn.completed().await;
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let mut messages = vec![
        Message::user(PROMPT),
        Message::assistant(vec![ContentPart::text("done")]),
        delivery("cursor-1", &completed(first.child(), "one")),
    ];
    assert_eq!(requests[1].messages, messages);
    messages.extend(exchange("fetch", wait, "two"));
    messages.push(delivery("step-1", &completed(third.child(), "three")));
    assert_eq!(requests[2].messages, messages);
    let history = parent.history();
    parent.shutdown().await.unwrap();
    drop(coordinator);
    drop(parent);
    let resumed = runtime
        .start_session(StartSession::resume(id))
        .await
        .unwrap();
    let coordinator =
        DelegationCoordinator::new(&resumed, factory, DelegationConfig::default()).unwrap();
    coordinator.recover().await.unwrap();
    assert_eq!(resumed.history(), history);
    assert!(coordinator.take_ready_task_outcomes().is_empty());
    assert_eq!(
        coordinator.task_outcome(third.child()).unwrap().as_ref(),
        Some(&third)
    );
    assert_eq!(stores.legacy_saves.load(Ordering::Relaxed), 0);
}
