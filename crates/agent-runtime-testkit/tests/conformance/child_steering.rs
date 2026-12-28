//! Drive steering through a real delegated provider/tool loop. The tool and
//! the parent's policy can each pause independently; no sleeps decide races.
use std::sync::Arc;
use std::time::Duration;

use agent_runtime::delegation::ChildSteerRejectionReason as Reason;
use agent_runtime::prelude::*;
use agent_runtime::provider::fake::{ScriptedStream, tool_call_fragments};
use agent_runtime::registry::Permission;
use agent_runtime_testkit::conformance::delegation::{
    ScriptedChildFactory, blocking_child_script, child_spec, parent_session, text_child_script,
};
use agent_runtime_testkit::scenarios::fake_model_profile;
use agent_runtime_testkit::tools::EchoTool;
use agent_runtime_testkit::{InMemoryCheckpointStore, InMemorySessionStore};
use async_trait::async_trait;
use futures_util::{FutureExt, StreamExt};
use serde_json::Value;
use tokio::sync::Notify;

#[derive(Debug, Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

impl Gate {
    async fn pause(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }

    async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .expect("did not reach gate");
    }
}

#[async_trait]
impl LegacyTool for Gate {
    fn name(&self) -> &str {
        EchoTool.name()
    }
    fn description(&self) -> &str {
        EchoTool.description()
    }
    fn input_schema(&self) -> Value {
        EchoTool.input_schema()
    }
    fn effects(&self) -> ToolEffects {
        EchoTool.effects()
    }
    async fn invoke_legacy(&self, args: Value, ctx: &InvocationContext) -> Result<ToolOutcome> {
        tokio::select! {
            _ = ctx.cancel.cancelled() => Err(RuntimeError::cancelled("echo cancelled")),
            _ = self.pause() => EchoTool.invoke_legacy(args, ctx).await,
        }
    }
}

#[derive(Debug)]
enum Policy {
    Allow,
    Deny,
    Pause(Arc<Gate>),
}

#[derive(Debug)]
struct SteerCheck {
    id: SecurityCheckId,
    revision: SecurityCheckRevision,
    policy: Policy,
}

#[async_trait]
impl SecurityCheck for SteerCheck {
    fn id(&self) -> &SecurityCheckId {
        &self.id
    }
    fn revision(&self) -> &SecurityCheckRevision {
        &self.revision
    }
    async fn evaluate(
        &self,
        request: &AuthorizationRequest,
        _: &Cancellation,
    ) -> SecurityCheckOutcome {
        if request.action.as_str() == "delegation.steer" {
            match &self.policy {
                Policy::Deny => {
                    return SecurityCheckOutcome::Deny {
                        code: DecisionCode::other("no_steering"),
                    };
                }
                Policy::Pause(gate) => gate.pause().await,
                Policy::Allow => {}
            }
        }
        SecurityCheckOutcome::Allow {
            constraints: GrantConstraints::unconstrained(),
        }
    }
}

struct Running {
    _runtime: Runtime,
    parent: SessionHandle,
    coordinator: DelegationCoordinator,
    child: ChildId,
    session: SessionHandle,
    tool: Arc<Gate>,
    provider: Arc<FakeProvider>,
}

impl Running {
    async fn start(policy: Policy, durable: bool) -> Self {
        let sessions = Arc::new(InMemorySessionStore::new());
        let checkpoints = Arc::new(InMemoryCheckpointStore::new());
        let mut builder = RuntimeBuilder::new(ModelId::new("fake"))
            .provider(Arc::new(FakeProvider::text_reply("parent")))
            .model_profile(fake_model_profile())
            .security_check(
                Arc::new(SteerCheck {
                    id: SecurityCheckId::new("steer-check"),
                    revision: SecurityCheckRevision::new("1"),
                    policy,
                }),
                SecurityCheckMode::Authoritative,
                PermissionSet::single(Permission::other(DELEGATION_PERMISSION.to_owned())),
                ActionClass::new("delegation"),
            );
        if durable {
            builder = builder
                .session_store(sessions.clone())
                .checkpoint_store(checkpoints.clone());
        }
        let runtime = builder.build().unwrap();
        let parent = runtime.start_session(StartSession::new()).await.unwrap();
        let tool = Arc::new(Gate::default());
        let mut scripts = Vec::new();
        for id in ["first", "second"] {
            let mut call = tool_call_fragments(0, id, "echo", r#"{"value":"echoed"}"#);
            call.push(ProviderStreamEvent::Finish {
                reason: FinishReason::ToolCalls,
            });
            scripts.push(ScriptedStream::new(call));
            scripts.extend(text_child_script(id));
        }
        let mut factory = ScriptedChildFactory::new(vec![scripts]).with_tools(vec![tool.clone()]);
        if durable {
            factory = factory.with_durable_stores(sessions, checkpoints);
        }
        let factory = Arc::new(factory);
        let coordinator =
            DelegationCoordinator::new(&parent, factory.clone(), DelegationConfig::default())
                .unwrap();
        let SpawnOutcome::Spawned { child, handle } =
            coordinator.spawn(child_spec("task")).await.unwrap()
        else {
            panic!("expected a running child");
        };
        tool.wait().await;
        Self {
            _runtime: runtime,
            parent,
            coordinator,
            child,
            session: handle,
            tool,
            provider: factory.provider(0),
        }
    }

    async fn finish(&self) -> ChildStatus {
        self.tool.release.notify_one();
        let status = self.coordinator.wait(&self.child).await.unwrap();
        assert_eq!(status.state, ChildState::Idle);
        status
    }

    fn assert_not_delivered(&self) {
        for request in self.provider.requests() {
            assert!(
                !request
                    .messages
                    .iter()
                    .any(|m| m.joined_text().contains("private"))
            );
        }
        assert!(
            !self
                .session
                .history()
                .iter()
                .any(|m| m.joined_text().contains("private"))
        );
    }
}

#[tokio::test]
async fn steer_commits_after_the_tool_once_in_the_same_turn_and_idle_never_starts_another() {
    let run = Running::start(Policy::Allow, false).await;
    let c = &run.coordinator;
    let child = &run.child;
    let mut events = run.session.subscribe();
    let before = c.status(child).unwrap();
    let receipt = c
        .steer(child, UserInput::text("adjust focus"))
        .await
        .unwrap();
    assert_eq!(receipt.ordinal, 1);
    assert_eq!(c.status(child).unwrap(), before);
    assert_eq!(run.provider.requests().len(), 1);
    let status = run.finish().await;
    assert_eq!(status.turns_used, 1);
    assert_eq!(status.last_result.as_deref(), Some("first"));
    let requests = run.provider.requests();
    assert_eq!(requests.len(), 2);
    let messages = &requests[1].messages;
    let [.., tool, steer] = messages.as_slice() else {
        panic!("missing boundary")
    };
    assert!(
        matches!(tool.content.as_slice(), [ContentPart::ToolResult(result)] if !result.is_error)
    );
    assert_eq!(steer, &Message::user("adjust focus"));
    let mut committed = 0;
    let mut completed = 0;
    while let Some(Some(event)) = events.next().now_or_never() {
        match event.payload {
            RuntimeEvent::TurnSteerCommitted { steer, ordinal } => {
                assert_eq!((steer, ordinal), (receipt.id.clone(), receipt.ordinal));
                assert_eq!(event.turn.as_ref(), Some(&receipt.turn));
                committed += 1;
            }
            RuntimeEvent::TurnCompleted { .. } => {
                assert_eq!(event.turn.as_ref(), Some(&receipt.turn));
                completed += 1;
            }
            RuntimeEvent::TurnSteerDiscarded { .. } => panic!("unexpected discard"),
            _ => {}
        }
    }
    assert_eq!((committed, completed), (1, 1));
    let ready = c.take_ready_task_outcomes();
    assert!(
        matches!(ready.as_slice(), [ChildTaskOutcome::Completed { result, .. }] if result.turn == receipt.turn)
    );

    let input = UserInput::text("private idle input");
    let refusal = c.steer(child, input.clone()).await.unwrap_err();
    assert_eq!(
        refusal.reason,
        Reason::Turn(SteerRejectionReason::NoActiveTurn)
    );
    assert_eq!(refusal.into_input(), input);
    assert_eq!(c.status(child).unwrap(), status);
    assert_eq!(c.take_ready_task_outcomes(), ready);
    assert_eq!(run.provider.requests().len(), 2);
}

#[tokio::test]
async fn steer_on_last_allowed_task_preserves_previous_result_and_session_limits() {
    let run = Running::start(Policy::Allow, false).await;
    run.finish().await;
    let c = &run.coordinator;
    c.follow_up(&run.child, UserInput::text("next"))
        .await
        .unwrap();
    run.tool.wait().await;
    let before = c.status(&run.child).unwrap();
    assert_eq!(before.last_result.as_deref(), Some("first"));
    assert_eq!(before.turns_used, before.max_turns);
    let limit_bytes = SteerLimits::default().max_input_bytes;
    let input = UserInput::text("x".repeat(limit_bytes + 1));
    let refused = c.steer(&run.child, input.clone()).await.unwrap_err();
    assert_eq!(
        refused.reason,
        Reason::Turn(SteerRejectionReason::InputTooLarge { limit_bytes })
    );
    assert_eq!(refused.into_input(), input);
    let receipt = c.steer(&run.child, UserInput::text("more")).await.unwrap();
    assert_eq!(receipt.ordinal, 1);
    assert_eq!(c.status(&run.child).unwrap(), before);
    assert_eq!(run.finish().await.turns_used, 2);
    assert_eq!(
        run.provider.requests()[3].messages.last(),
        Some(&Message::user("more"))
    );
}

#[tokio::test]
async fn denied_steer_returns_exact_input_without_admission_or_disclosure() {
    let run = Running::start(Policy::Deny, false).await;
    let input = UserInput {
        parts: vec![
            ContentPart::text("private"),
            ContentPart::text("second part"),
        ],
    };
    let refusal = run
        .coordinator
        .steer(&run.child, input.clone())
        .await
        .unwrap_err();
    assert!(matches!(&refusal.reason, Reason::Denied(error) if error.kind == ErrorKind::Approval));
    assert!(!format!("{refusal:?} {refusal}").contains("private"));
    assert_eq!(refusal.into_input(), input);
    run.finish().await;
    run.assert_not_delivered();
}

#[derive(Clone, Copy)]
enum Race {
    Finish,
    FollowUp,
    Stop,
    Shutdown,
    ParentShutdown,
}

async fn race_during_authorization(race: Race) {
    let gate = Arc::new(Gate::default());
    let run = Running::start(Policy::Pause(gate.clone()), false).await;
    let c = &run.coordinator;
    let child = &run.child;
    let input = UserInput::text("private delayed steer");
    let pending = c.steer(child, input.clone());
    tokio::pin!(pending);
    tokio::select! {
        _ = gate.wait() => {},
        result = &mut pending => panic!("admission bypassed policy: {result:?}"),
    }
    let expected = match race {
        Race::Finish => {
            assert_eq!(run.finish().await.turns_used, 1);
            Reason::Turn(SteerRejectionReason::NoActiveTurn)
        }
        Race::FollowUp => {
            run.finish().await;
            c.follow_up(child, UserInput::text("later task"))
                .await
                .unwrap();
            run.tool.wait().await;
            Reason::TurnChanged
        }
        Race::Stop => {
            c.stop(child).await.unwrap();
            Reason::Stopped
        }
        Race::Shutdown | Race::ParentShutdown => {
            // No yield: cancellation has won but the monitor still says Running.
            let handle = if matches!(race, Race::Shutdown) {
                &run.session
            } else {
                &run.parent
            };
            handle.cancel_session(CancelReason::Shutdown);
            Reason::Turn(SteerRejectionReason::Shutdown)
        }
    };
    gate.release.notify_one();
    let refusal = pending.await.unwrap_err();
    assert_eq!(refusal.reason, expected);
    assert_eq!(refusal.into_input(), input);
    if matches!(race, Race::FollowUp) {
        assert_eq!(run.finish().await.turns_used, 2);
    }
    run.assert_not_delivered();
    run.parent.shutdown().await.unwrap();
}

#[tokio::test]
async fn completion_wins_during_authorization_and_a_follow_up_cannot_inherit_a_steer() {
    race_during_authorization(Race::Finish).await;
    race_during_authorization(Race::FollowUp).await;
}

#[tokio::test]
async fn stop_and_shutdown_win_during_authorization() {
    race_during_authorization(Race::Stop).await;
    race_during_authorization(Race::Shutdown).await;
    race_during_authorization(Race::ParentShutdown).await;
}

#[tokio::test]
async fn stop_after_acceptance_discards_once_and_stopped_children_refuse_steering() {
    // A blocked response, unlike a cancelled tool, cannot commit a tool
    // result and drain the mailbox before the cancellation is observed.
    let (_runtime, parent) = parent_session(true).await;
    let factory = Arc::new(ScriptedChildFactory::new(vec![blocking_child_script()]));
    let coordinator =
        DelegationCoordinator::new(&parent, factory.clone(), DelegationConfig::default()).unwrap();
    let SpawnOutcome::Spawned { child, handle } =
        coordinator.spawn(child_spec("stream")).await.unwrap()
    else {
        panic!("expected a running child");
    };
    let mut events = handle.subscribe();
    let provider = factory.provider(0);
    tokio::time::timeout(Duration::from_secs(5), async {
        while provider.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let receipt = coordinator
        .steer(&child, UserInput::text("private pending"))
        .await
        .unwrap();
    coordinator.stop(&child).await.unwrap();
    let mut discarded = Vec::new();
    while let Some(Some(event)) = events.next().now_or_never() {
        match event.payload {
            RuntimeEvent::TurnSteerDiscarded { steer, .. } => discarded.push(steer),
            RuntimeEvent::TurnSteerCommitted { .. } => panic!("unexpected commit"),
            _ => {}
        }
    }
    assert_eq!(discarded, [receipt.id]);
    let input = UserInput::text("private stopped");
    let refusal = coordinator.steer(&child, input.clone()).await.unwrap_err();
    assert_eq!(refusal.reason, Reason::Stopped);
    assert_eq!(refusal.into_input(), input);
    assert_eq!(provider.requests().len(), 1);
    assert!(
        !handle
            .history()
            .iter()
            .any(|m| m.joined_text().contains("private"))
    );
}

#[tokio::test]
async fn interrupted_durable_child_is_not_rebound() {
    let run = Running::start(Policy::Allow, true).await;
    run.session.shutdown().await.unwrap();
    let status = run.coordinator.wait(&run.child).await.unwrap();
    assert!(matches!(status.state, ChildState::Interrupted { .. }));
    let input = UserInput::text("private interrupted");
    let refusal = run
        .coordinator
        .steer(&run.child, input.clone())
        .await
        .unwrap_err();
    assert_eq!(refusal.reason, Reason::Interrupted);
    assert_eq!(refusal.into_input(), input);
    assert_eq!(run.coordinator.status(&run.child).unwrap(), status);
    run.assert_not_delivered();
}
