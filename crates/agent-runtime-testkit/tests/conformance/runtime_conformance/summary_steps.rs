//! Flat compaction through real tool, planner and persistence boundaries.
use super::*;
use agent_runtime::harness::{SEMANTIC_SUMMARY_COMPONENT_ID, SummaryAttachment};
use agent_runtime_core::usage::SummaryReason;
use agent_runtime_testkit::InMemoryCheckpointStore;
use std::sync::OnceLock;

#[derive(Debug, Default)]
struct Read(OnceLock<SessionHandle>);

#[async_trait]
impl LegacyTool for Read {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        "Read a page"
    }
    fn input_schema(&self) -> serde_json::Value {
        json!({"type":"object"})
    }
    fn effects(&self) -> ToolEffects {
        ToolEffects::default()
    }
    async fn invoke_legacy(
        &self,
        args: serde_json::Value,
        _: &InvocationContext,
    ) -> Result<ToolOutcome, RuntimeError> {
        if args["page"] == 50
            && let Some(session) = self.0.get()
        {
            session
                .steer_current_turn(None, UserInput::text("keep the tests"))
                .unwrap();
        }
        Ok(ToolOutcome::text("x".repeat(640)))
    }
}

#[derive(Debug, Default)]
struct Notes {
    mode: &'static str,
    calls: Mutex<Vec<SummaryModelRequest>>,
    entered: tokio::sync::Notify,
}
#[async_trait]
impl SummaryModel for Notes {
    fn id(&self) -> &str {
        if self.mode == "writer" {
            "new-writer"
        } else {
            "notes"
        }
    }
    fn revision(&self) -> RegistryRevision {
        RegistryRevision::new(if self.mode == "revision" {
            "notes-v2"
        } else {
            "notes-v1"
        })
    }
    fn timeout(&self) -> Duration {
        if self.mode == "timeout" {
            Duration::from_millis(15)
        } else {
            Duration::from_secs(60)
        }
    }
    async fn summarize(
        &self,
        request: &SummaryModelRequest,
    ) -> Result<SummaryModelResponse, RuntimeError> {
        let n = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(request.clone());
            calls.len()
        };
        self.entered.notify_one();
        match self.mode {
            "fail" => Err(RuntimeError::internal("unavailable")),
            "hang" | "timeout" => std::future::pending().await,
            "policy" | "limits" => Ok(SummaryModelResponse {
                text: "short".into(),
                attachments: vec![],
                usage: UsageDelta::new(),
            }),
            _ => Ok(SummaryModelResponse {
                text: if self.mode == "long" {
                    "long notes ".repeat(30)
                } else {
                    format!("notes {n}")
                },
                attachments: vec![SummaryAttachment {
                    label: "file".into(),
                    text: format!("fresh {n}"),
                }],
                usage: UsageDelta::new(),
            }),
        }
    }
}

fn steps(n: u32) -> Arc<FakeProvider> {
    step_range(0..n)
}

fn step_range(range: std::ops::Range<u32>) -> Arc<FakeProvider> {
    let mut scripts = Vec::new();
    for step in range {
        let mut events = Vec::new();
        for slot in 0..2 {
            let page = step * 2 + slot;
            events.extend(tool_call_fragments(
                slot,
                &format!("call-{page}"),
                "read",
                &json!({"page":page}).to_string(),
            ));
        }
        events.push(ProviderStreamEvent::Finish {
            reason: FinishReason::ToolCalls,
        });
        scripts.push(ScriptedStream::new(events));
    }
    scripts.push(ScriptedStream::new(vec![
        ProviderStreamEvent::TextDelta {
            text: "done".into(),
        },
        ProviderStreamEvent::Finish {
            reason: FinishReason::Stop,
        },
    ]));
    Arc::new(FakeProvider::new(
        "fake",
        Capabilities::basic_streaming(),
        scripts,
    ))
}

fn builder(
    provider: Arc<FakeProvider>,
    model: Arc<Notes>,
    budget: u64,
    tool: Arc<Read>,
) -> RuntimeBuilder {
    let mut policy = SemanticSummaryPolicy {
        input_budget_tokens: budget,
        retain_exchange_tokens: Some(if budget > 5000 { 1800 } else { 0 }),
        ..SemanticSummaryPolicy::new(RegistryRevision::new("test"))
    };
    if matches!(model.mode, "fail" | "timeout" | "recover") {
        policy.trigger_percent = 6;
        policy.retain_exchange_tokens = Some(0);
    }
    if model.mode == "policy" {
        policy.revision = RegistryRevision::new("new-policy");
    }
    if matches!(model.mode, "limits" | "policy") {
        policy.max_summary_chars = 256;
        policy.max_attachments = 0;
    }
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(25_024, 24_000, 1024),
        ))
        .provider(provider)
        .approval(Arc::new(AllowAll))
        .tool(tool)
        .semantic_summary(Arc::new(
            SemanticSummaryCoordinator::new(
                Arc::new(ScenarioArtifactStore::default()),
                model,
                policy,
            )
            .unwrap(),
        ))
}

fn assert_closed(messages: &[Message]) {
    let mut pending = BTreeSet::new();
    for message in messages {
        for part in &message.content {
            match part {
                ContentPart::ToolCall(call) => assert!(pending.insert(&call.id)),
                ContentPart::ToolResult(result) => assert!(pending.remove(&result.call_id)),
                _ => {}
            }
        }
    }
    assert!(pending.is_empty());
}

#[tokio::test]
async fn one_user_120_steps_two_cuts_keep_parallel_results_steer_and_prefix() {
    let provider = steps(120);
    let notes = Arc::new(Notes::default());
    let tool = Arc::new(Read::default());
    let observer = RecordingObserver::shared();
    let runtime = builder(provider.clone(), notes.clone(), 24_000, tool.clone())
        .observer(observer.clone())
        .build()
        .unwrap();
    let session = runtime.start_session(StartSession::new()).await.unwrap();
    tool.0.set(session.clone()).unwrap();
    session.run(UserInput::text("implement")).await.unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 121);
    let snapshot = session.snapshot();
    assert_eq!(snapshot.history.len(), 363);
    let reports: Vec<_> = snapshot
        .usage
        .records()
        .iter()
        .filter_map(|r| r.provenance.summary.as_ref())
        .collect();
    assert_eq!(reports.len(), 2);
    let calls = notes.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    for (n, (call, report)) in calls.iter().zip(reports).enumerate() {
        assert_eq!(report.reason, SummaryReason::InsideTurn);
        assert_eq!(report.covered_messages, call.omitted.len());
        assert!(report.tokens_before >= 20_400 && report.tokens_after < 2_000);
        assert_closed(&call.omitted);
        assert_closed(&call.kept);
        assert!(
            call.kept
                .iter()
                .any(|m| m.joined_text() == "keep the tests")
        );
        assert_eq!(call.kept[0], Message::user("implement"));
        assert!(
            !call
                .messages
                .iter()
                .any(|m| m.joined_text().contains("fresh"))
        );
        let i = (report.history_len - 2) / 3;
        let sent = &requests[i].messages;
        assert!(sent[0].joined_text().contains(&format!(
            "notes {}\n\nfile:\nfresh {}",
            n + 1,
            n + 1
        )));
        assert_eq!(sent[1..], *call.kept);
    }
    assert!(calls[1].messages[0].joined_text().contains("notes 1"));
    // The notes are in every later request; each summary is reported once.
    let compacted = observer
        .payloads()
        .into_iter()
        .filter(|event| matches!(event, RuntimeEvent::ContextCompacted { .. }))
        .count();
    assert_eq!(compacted, 2);
    for pair in requests.windows(2) {
        if pair[0].messages[0] == pair[1].messages[0] {
            assert!(pair[1].messages.starts_with(&pair[0].messages));
        }
    }
}

#[tokio::test]
async fn failure_or_deadline_backs_off_and_stops_after_three_tries() {
    for mode in ["fail", "timeout"] {
        let provider = steps(13);
        let observer = RecordingObserver::shared();
        let checkpoints = Arc::new(InMemoryCheckpointStore::new());
        let notes = Arc::new(Notes {
            mode,
            ..Notes::default()
        });
        let runtime = builder(provider.clone(), notes.clone(), 18_000, Arc::default())
            .checkpoint_store(checkpoints.clone())
            .observer(observer.clone())
            .build()
            .unwrap();
        let session = runtime.start_session(StartSession::new()).await.unwrap();
        session.run(UserInput::text("go")).await.unwrap();
        assert_eq!(provider.requests().len(), 14);
        assert_eq!(session.history().last().unwrap().joined_text(), "done");
        assert_eq!(notes.calls.lock().unwrap().len(), 3);
        let reports = observer
            .payloads()
            .into_iter()
            .filter_map(|event| match event {
                RuntimeEvent::Usage { record } if record.provenance.failed => {
                    record.provenance.summary
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reports.iter().map(|r| r.attempt).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        for pair in reports.windows(2) {
            assert!(pair[1].tokens_before - pair[0].tokens_before >= 900);
            assert!(pair[1].history_len > pair[0].history_len + 3);
        }
        let downgrades = observer
            .payloads()
            .into_iter()
            .filter_map(|e| match e {
                RuntimeEvent::Downgrade { capability, detail }
                    if capability == "semantic_summary" =>
                {
                    Some(detail)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(downgrades.len(), 3);
        for (index, detail) in downgrades.iter().enumerate() {
            assert!(detail.ends_with(&format!("(try {}/3)", index + 1)));
        }

        // Resume the exact second failure with a working model. The third
        // attempt must happen at the same step and must be allowed to succeed.
        let (checkpoint, step) = checkpoints
            .history(session.id())
            .into_iter()
            .find_map(|c| match c.state {
                TurnState::Planning { step }
                    if c.snapshot
                        .usage
                        .records()
                        .last()
                        .and_then(|r| r.provenance.summary.as_ref())
                        .is_some_and(|r| r.attempt == 2) =>
                {
                    Some((c, step))
                }
                _ => None,
            })
            .unwrap();
        let cold = Arc::new(InMemoryCheckpointStore::new());
        let saved = serde_json::to_vec(&checkpoint).unwrap();
        cold.seed(serde_json::from_slice(&saved).unwrap()).unwrap();
        let observer = RecordingObserver::shared();
        let model = Arc::new(Notes {
            mode: "recover",
            ..Notes::default()
        });
        let stop = (reports[2].history_len as u32 - 1) / 3;
        let runtime = builder(
            step_range(step..stop),
            model.clone(),
            18_000,
            Arc::default(),
        )
        .checkpoint_store(cold)
        .observer(observer.clone())
        .build()
        .unwrap();
        let resumed = runtime
            .start_session(StartSession::resume(session.id().clone()))
            .await
            .unwrap();
        wait_for_terminal(&observer).await;
        assert_eq!(model.calls.lock().unwrap().len(), 1);
        let snapshot = resumed.snapshot();
        let success = snapshot
            .usage
            .records()
            .iter()
            .find(|r| !r.provenance.failed && r.provenance.summary.is_some())
            .unwrap();
        assert_eq!(success.provenance.summary.as_ref().unwrap().attempt, 3);
        assert_eq!(
            success.provenance.summary.as_ref().unwrap().history_len,
            reports[2].history_len
        );
    }
}

#[tokio::test]
async fn cancellation_interrupts_pending_summary_before_provider_io() {
    let provider = steps(8);
    let observer = RecordingObserver::shared();
    let notes = Arc::new(Notes {
        mode: "hang",
        ..Notes::default()
    });
    let runtime = builder(provider.clone(), notes.clone(), 1200, Arc::default())
        .observer(observer.clone())
        .build()
        .unwrap();
    let session = runtime.start_session(StartSession::new()).await.unwrap();
    let turn = session.send(UserInput::text("go")).unwrap();
    tokio::time::timeout(Duration::from_secs(3), notes.entered.notified())
        .await
        .unwrap();
    let count = provider.requests().len();
    turn.interrupt(CancelReason::UserRequested);
    tokio::time::timeout(Duration::from_secs(3), turn.completed())
        .await
        .unwrap();
    assert_eq!(count, provider.requests().len());
    assert!(observer.payloads().iter().any(|e| matches!(
        e,
        RuntimeEvent::TurnCompleted {
            finish: TurnFinish::Cancelled { .. },
            ..
        }
    )));
}

#[tokio::test]
async fn crash_after_summary_commit_rebuilds_request_bytes_in_new_process() {
    let checkpoints = Arc::new(InMemoryCheckpointStore::new());
    if let Ok(mode) = std::env::var("FLAT_CHECKPOINT_STDIN") {
        let mode = match mode.as_str() {
            "writer" => "writer",
            "revision" => "revision",
            "policy" => "policy",
            "limits" => "limits",
            _ => "",
        };
        let notes = Arc::new(Notes {
            mode,
            ..Notes::default()
        });
        let (checkpoint, expected): (TurnCheckpoint, Vec<u8>) =
            serde_json::from_reader(std::io::stdin()).unwrap();
        let id = checkpoint.session.clone();
        checkpoints.seed(checkpoint).unwrap();
        let observer = RecordingObserver::shared();
        let provider = Arc::new(FakeProvider::new(
            "fake",
            Capabilities::basic_streaming(),
            (0..2)
                .map(|_| {
                    ScriptedStream::new(vec![
                        ProviderStreamEvent::TextDelta {
                            text: "answer".into(),
                        },
                        ProviderStreamEvent::Finish {
                            reason: FinishReason::Stop,
                        },
                    ])
                })
                .collect::<Vec<_>>(),
        ));
        let runtime = builder(provider.clone(), notes.clone(), 1200, Arc::default())
            .checkpoint_store(checkpoints)
            .observer(observer.clone())
            .build()
            .unwrap();
        let session = runtime
            .start_session(StartSession::resume(id))
            .await
            .unwrap();
        wait_for_terminal(&observer).await;
        assert_eq!(
            provider.requests().len(),
            1,
            "{mode}: {:?}",
            observer.payloads()
        );
        assert!(notes.calls.lock().unwrap().is_empty());
        assert_eq!(
            serde_json::to_vec(&provider.requests()[0]).unwrap(),
            expected
        );
        session.run(UserInput::text("more")).await.unwrap();
        let result = session.try_idle_semantic_compaction().await.unwrap();
        let agent_runtime::runtime::SemanticIdleCompactionAdmission::Accepted {
            summary: Some(next),
            ..
        } = result
        else {
            panic!("no successor: {result:?}")
        };
        assert_eq!(next.model_id, notes.id());
        assert_eq!(next.model_revision, notes.revision());
        let snapshot = session.snapshot();
        let report = snapshot
            .usage
            .records()
            .last()
            .unwrap()
            .provenance
            .summary
            .as_deref()
            .unwrap();
        assert_eq!(report.model_id, notes.id());
        assert_eq!(report.model_revision, notes.revision().as_str());
        assert_eq!(report.policy_revision, next.policy_revision.as_str());
        let calls = notes.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].messages[0].joined_text().contains("long notes"));
        assert!(!calls[0].messages[0].joined_text().contains("fresh"));
        return;
    }
    let notes = Arc::new(Notes {
        mode: "long",
        ..Notes::default()
    });
    let provider = steps(5);
    let runtime = builder(provider.clone(), notes, 1200, Arc::default())
        .checkpoint_store(checkpoints.clone())
        .build()
        .unwrap();
    let session = runtime.start_session(StartSession::new()).await.unwrap();
    session.run(UserInput::text("go")).await.unwrap();
    let (checkpoint, i) = checkpoints
        .history(session.id())
        .into_iter()
        .find_map(|c| match c.state {
            TurnState::Planning { step }
                if c.snapshot
                    .extension_state
                    .contains_key(SEMANTIC_SUMMARY_COMPONENT_ID) =>
            {
                Some((c, step as usize))
            }
            _ => None,
        })
        .expect("summary and usage committed before the request");
    assert!(
        checkpoint
            .snapshot
            .usage
            .records()
            .last()
            .unwrap()
            .provenance
            .summary
            .is_some()
    );
    let expected = serde_json::to_vec(&provider.requests()[i]).unwrap();
    for mode in ["unchanged", "writer", "revision", "policy", "limits"] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--test-threads=4",
            ])
            .env("FLAT_CHECKPOINT_STDIN", mode)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), &(&checkpoint, &expected)).unwrap();
        assert!(child.wait().unwrap().success(), "{mode}");
    }
}

#[tokio::test]
async fn host_handoff_uses_lower_threshold_and_resumes_under_a_smaller_window() {
    use agent_runtime::runtime::SemanticIdleCompactionAdmission;
    let sessions = Arc::new(agent_runtime_testkit::InMemorySessionStore::new());
    let model = Arc::new(Notes::default());
    let history = (0..8)
        .flat_map(|_| {
            [
                Message::user("important"),
                Message::text(Role::Assistant, "x".repeat(4000)),
            ]
        })
        .collect();
    let runtime = builder(steps(0), model.clone(), 24_000, Arc::default())
        .session_store(sessions.clone())
        .build()
        .unwrap();
    let id = SessionId::new("handoff");
    let source = runtime
        .start_session(StartSession::create(id.clone(), history))
        .await
        .unwrap();
    assert!(matches!(
        source
            .try_semantic_compaction("before_switch", 10_000)
            .await
            .unwrap(),
        SemanticIdleCompactionAdmission::Accepted { summary: None, .. }
    ));
    let SemanticIdleCompactionAdmission::Accepted {
        summary: Some(summary),
        ..
    } = source
        .try_semantic_compaction("before_switch", 2500)
        .await
        .unwrap()
    else {
        panic!("handoff summary missing")
    };
    assert_eq!(summary.purpose, "before_switch");
    assert_eq!(summary.attachments[0].text, "fresh 1");
    assert_eq!(summary.retained_users.len(), 7);
    let report = source.snapshot().usage.records()[0]
        .provenance
        .summary
        .clone()
        .unwrap();
    assert_eq!(report.reason, SummaryReason::Host);
    assert!(report.tokens_before > 8000 && report.tokens_after < 2500);
    source.shutdown().await.unwrap();
    let provider = steps(0);
    let runtime = builder(provider.clone(), model.clone(), 3000, Arc::default())
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(4000, 3000, 1000),
        ))
        .session_store(sessions)
        .build()
        .unwrap();
    let resumed = runtime
        .start_session(StartSession::resume(id))
        .await
        .unwrap();
    resumed.run(UserInput::text("continue")).await.unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].messages[0].joined_text().contains("fresh 1"));
    assert_eq!(
        requests[0]
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .count(),
        9
    );
    assert_eq!(model.calls.lock().unwrap().len(), 1);
}

#[derive(Debug)]
struct Refuse;
#[async_trait]
impl ArtifactStore for Refuse {
    async fn put(&self, _: ArtifactWrite) -> Result<ArtifactRef, ArtifactError> {
        Err(ArtifactError::AccessDenied)
    }
    async fn read(&self, _: ArtifactRead) -> Result<ArtifactChunk, ArtifactError> {
        Err(ArtifactError::AccessDenied)
    }
}

#[tokio::test]
async fn two_hundred_pictures_are_placeholders_and_a_store_error_is_not_fatal() {
    use agent_runtime::runtime::SemanticIdleCompactionAdmission;
    for offline in [false, true] {
        let store = Arc::new(ScenarioArtifactStore::default());
        let sink: Arc<dyn ArtifactStore> = if offline {
            Arc::new(Refuse)
        } else {
            store.clone()
        };
        let model = Arc::new(Notes::default());
        let policy = SemanticSummaryPolicy {
            input_budget_tokens: 24000,
            retain_user_tokens: 50,
            retain_exchange_tokens: Some(0),
            ..SemanticSummaryPolicy::new(RegistryRevision::new("photo"))
        };
        let provider = steps(0);
        let observer = RecordingObserver::shared();
        let runtime = RuntimeBuilder::new(ModelId::new("fake"))
            .model_profile(scenarios::fake_model_profile())
            .provider(provider.clone())
            .semantic_summary(Arc::new(
                SemanticSummaryCoordinator::new(sink, model, policy).unwrap(),
            ))
            .observer(observer.clone())
            .build()
            .unwrap();
        let image = ContentPart::Image {
            url: format!("data:image/png;base64,{}", "a".repeat(8192)),
            detail: None,
        };
        let history = vec![
            Message {
                role: Role::User,
                content: vec![image; 200],
            },
            Message::text(Role::Assistant, "saw images"),
            Message::user("latest"),
            Message::text(Role::Assistant, "ok"),
        ];
        let session = runtime
            .start_session(StartSession::new().with_history(history.clone()))
            .await
            .unwrap();
        let SemanticIdleCompactionAdmission::Accepted {
            summary: Some(summary),
            fallback_reason: None,
            ..
        } = session.try_idle_semantic_compaction().await.unwrap()
        else {
            panic!("lost notes")
        };
        assert_eq!(summary.source_artifact.is_none(), offline);
        if !offline {
            let stored = store.stored.lock().unwrap();
            let bytes = &stored.as_ref().unwrap().1;
            assert!(bytes.len() < 16000);
            assert!(!String::from_utf8_lossy(bytes).contains("base64"));
        }
        assert_eq!(session.history(), history);
        assert!(observer.payloads().iter().any(|e|matches!(e,RuntimeEvent::Usage{record} if record.provenance.summary.as_ref().is_some_and(|r| r.reason==SummaryReason::Idle && r.original_stored!=offline))));
        session.run(UserInput::text("continue")).await.unwrap();
        assert!(
            provider.requests()[0].messages[0]
                .joined_text()
                .contains("fresh 1")
        );
    }
}
