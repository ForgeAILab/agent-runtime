use std::collections::BTreeMap;
use std::sync::Mutex;

use agent_runtime_core::artifact::{
    ArtifactChunk, ArtifactDigest, ArtifactError, ArtifactId, ArtifactRead, ArtifactRef,
};
use agent_runtime_core::catalog::{ModelLimits, ResolvedModelProfile};
use agent_runtime_core::clock::Timestamp;
use agent_runtime_core::content::UserInput;
use agent_runtime_core::ids::{SessionId, TurnId};
use agent_runtime_core::provider::{Capabilities, FinishReason, ModelId, ProviderStreamEvent};
use agent_runtime_core::usage::CounterKind;
use agent_runtime_provider::fake::{FakeProvider, ScriptedStream};

use crate::runtime::{RuntimeBuilder, StartSession};

use super::*;

#[derive(Debug, Default)]
struct MemoryArtifacts {
    values: Mutex<BTreeMap<ArtifactId, (ArtifactRef, Vec<u8>)>>,
}

#[async_trait]
impl ArtifactStore for MemoryArtifacts {
    async fn put(&self, write: ArtifactWrite) -> Result<ArtifactRef, ArtifactError> {
        let id = ArtifactId::new(format!("source-{}", write.idempotency_key))?;
        let reference = ArtifactRef {
            id: id.clone(),
            digest: ArtifactDigest::new("sha256", format!("{:064x}", write.bytes.len()))?,
            media_type: write.media_type,
            byte_length: write.bytes.len() as u64,
            sensitivity: write.sensitivity,
            retention: write.retention,
            provenance: write.provenance,
        };
        self.values
            .lock()
            .unwrap()
            .insert(id, (reference.clone(), write.bytes));
        Ok(reference)
    }

    async fn read(&self, read: ArtifactRead) -> Result<ArtifactChunk, ArtifactError> {
        let values = self.values.lock().unwrap();
        let (reference, bytes) = values.get(&read.id).ok_or(ArtifactError::NotFound)?;
        if reference.provenance.session != read.session {
            return Err(ArtifactError::AccessDenied);
        }
        let start = read.offset as usize;
        let end = start.saturating_add(read.limit as usize).min(bytes.len());
        Ok(ArtifactChunk {
            reference: reference.clone(),
            bytes: bytes[start..end].to_vec(),
            offset: read.offset,
            next_offset: (end < bytes.len()).then_some(end as u64),
        })
    }
}

#[derive(Debug)]
struct FixedSummary;

#[async_trait]
impl SummaryModel for FixedSummary {
    fn id(&self) -> &str {
        "summary-model"
    }

    fn revision(&self) -> RegistryRevision {
        RegistryRevision::new("summary-model-v1")
    }

    async fn summarize(
        &self,
        request: &SummaryModelRequest,
    ) -> Result<SummaryModelResponse, RuntimeError> {
        assert!(matches!(
            request.purpose.as_str(),
            SEMANTIC_SUMMARY_PURPOSE | SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE
        ));
        Ok(SummaryModelResponse {
            attachments: Vec::new(),
            text: "Earlier turns established the implementation constraints.".into(),
            usage: UsageDelta::new()
                .with(CounterKind::InputUncached, 10)
                .with(CounterKind::Output, 5),
        })
    }
}

fn history(turns: usize) -> Vec<Message> {
    (0..turns)
        .flat_map(|index| {
            [
                Message::user(format!("request {index}")),
                Message::assistant(vec![ContentPart::text(format!("answer {index}"))]),
            ]
        })
        .collect()
}

/// A ledger of provider attempts with the given input costs.
fn ledger(inputs: &[u64]) -> Vec<UsageRecord> {
    inputs
        .iter()
        .map(|tokens| UsageRecord {
            source: UsageSource::ProviderAttempt,
            provenance: Provenance::default(),
            delta: UsageDelta::new().with(CounterKind::InputUncached, *tokens),
        })
        .collect()
}

fn pressure_coordinator(budget: u64) -> SemanticSummaryCoordinator {
    SemanticSummaryCoordinator::new(
        Arc::new(MemoryArtifacts::default()),
        Arc::new(FixedSummary),
        SemanticSummaryPolicy {
            retain_user_tokens: 14,
            retain_exchange_tokens: Some(12),
            trigger_percent: 85,
            input_budget_tokens: budget,
            ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
        },
    )
    .expect("a valid policy")
}

fn commit_view(usage: Vec<UsageRecord>) -> TurnCommitView {
    TurnCommitView {
        session: SessionId::new("s"),
        turn: TurnId::new("t"),
        finish: TurnFinish::Completed,
        provider_error_kind: None,
        visible_output: true,
        history: Arc::from(history(6)),
        state: None,
        usage: Arc::from(usage),
        started_at: Timestamp::ZERO,
        planned_input_tokens: None,
        committed_at: Timestamp::ZERO,
    }
}

async fn summarized(coordinator: &SemanticSummaryCoordinator, usage: Vec<UsageRecord>) -> bool {
    let commit = coordinator
        .after_commit(&commit_view(usage))
        .await
        .expect("a commit patch");
    commit.state.is_some()
}

#[tokio::test]
async fn a_long_session_of_small_turns_is_not_summarized() {
    // Six turns, well past the floor, but the conversation has barely grown
    // against a 100k budget. The old turn-count trigger would have fired a
    // paid model call here and reclaimed nearly nothing.
    let coordinator = pressure_coordinator(100_000);
    assert!(!summarized(&coordinator, ledger(&[2_000, 2_100, 2_300])).await);
}

#[tokio::test]
async fn one_large_tool_result_triggers_summarization() {
    let coordinator = pressure_coordinator(100_000);
    assert!(summarized(&coordinator, ledger(&[2_000, 2_100, 95_000])).await);
}

#[test]
fn the_planners_higher_count_brings_the_summary_forward() {
    // Measured on a 26K window: the planner stopped fitting requests at
    // 25,996 by its count, where the provider reported 20,696.
    let coordinator = pressure_coordinator(26_000);
    let usage = ledger(&[3_717, 18_909]);
    assert!(!coordinator.under_context_pressure(&usage, None));
    assert!(coordinator.under_context_pressure(&usage, Some(23_801)));
    // A lower estimate never delays it.
    let full = ledger(&[3_717, 25_000]);
    assert!(coordinator.under_context_pressure(&full, Some(12_000)));
    // Early in the session both counts agree that there is room.
    assert!(!coordinator.under_context_pressure(&ledger(&[3_717, 9_080]), Some(11_595)));
}

#[tokio::test]
async fn a_larger_prefix_does_not_advance_the_trigger() {
    // Two sessions whose conversation bodies cost identically; one simply
    // starts with far more instructions and skills activated. Measuring
    // total usage would summarize the second one earlier for no reason
    // related to how much conversation it is actually holding.
    let coordinator = pressure_coordinator(100_000);
    let lean = summarized(&coordinator, ledger(&[2_000, 2_000 + 40_000])).await;
    let heavy = summarized(&coordinator, ledger(&[40_000, 40_000 + 40_000])).await;
    assert_eq!(lean, heavy, "prefix size changed the decision");
    assert!(!lean, "40k of growth is under 85% of either headroom");
}

#[tokio::test]
async fn pressure_alone_is_enough_even_in_a_young_session() {
    let coordinator = pressure_coordinator(100_000);
    let commit = coordinator
        .after_commit(&TurnCommitView {
            session: SessionId::new("s"),
            turn: TurnId::new("t"),
            finish: TurnFinish::Completed,
            provider_error_kind: None,
            visible_output: true,
            // Three user turns, below the floor of four.
            history: Arc::from(history(3)),
            state: None,
            usage: Arc::from(ledger(&[2_000, 99_000])),
            started_at: Timestamp::ZERO,
            planned_input_tokens: None,
            committed_at: Timestamp::ZERO,
        })
        .await
        .expect("a commit patch");
    assert!(commit.state.is_some());
}

#[tokio::test]
async fn summary_spend_does_not_feed_the_trigger() {
    let coordinator = pressure_coordinator(100_000);
    let mut usage = ledger(&[2_000, 2_100]);
    // A previous summary call, separately attributed. If this counted, one
    // summary would argue for the next.
    usage.push(UsageRecord {
        source: UsageSource::SemanticSummary,
        provenance: Provenance::default(),
        delta: UsageDelta::new().with(CounterKind::InputUncached, 95_000),
    });
    assert!(!summarized(&coordinator, usage).await);
}

#[tokio::test]
async fn cache_written_tokens_count_toward_context_size() {
    // Anthropic reports the cacheable prefix as `cache_creation_input_tokens`
    // on the request that first writes it. Omitting that counter would
    // measure a session's opening turn as nearly empty and then read the
    // whole prefix back as conversation growth on the next one.
    let coordinator = pressure_coordinator(100_000);
    let write_heavy = vec![
        UsageRecord {
            source: UsageSource::ProviderAttempt,
            provenance: Provenance::default(),
            delta: UsageDelta::new()
                .with(CounterKind::InputUncached, 50)
                .with(CounterKind::CacheWrite, 40_000),
        },
        UsageRecord {
            source: UsageSource::ProviderAttempt,
            provenance: Provenance::default(),
            delta: UsageDelta::new()
                .with(CounterKind::InputUncached, 150)
                .with(CounterKind::InputCached, 40_000),
        },
    ];
    // Real growth is ~100 tokens against a ~60k headroom. Counting only
    // uncached+cached would score this as 40k of growth from a 50-token
    // baseline — the prefix mistaken for conversation.
    assert!(!summarized(&coordinator, write_heavy).await);
}

#[tokio::test]
async fn an_unmeasurable_ledger_uses_history_tokens() {
    // A provider adapter that reports no usage must not silently lose
    // semantic summarization.
    let coordinator = pressure_coordinator(100_000);
    assert!(!summarized(&coordinator, Vec::new()).await);
}

#[tokio::test]
async fn idle_compaction_forces_the_idle_purpose_and_projects_canonical_history() {
    let coordinator = pressure_coordinator(100_000_000);
    let history = history(6);
    let patch = coordinator
        .after_idle_compaction(&TurnCommitView {
            session: SessionId::new("s"),
            turn: TurnId::new("idle"),
            finish: TurnFinish::Completed,
            provider_error_kind: None,
            visible_output: false,
            history: Arc::from(history.clone()),
            state: None,
            usage: Arc::from(ledger(&[2_000, 2_100, 2_200])),
            started_at: Timestamp::ZERO,
            planned_input_tokens: None,
            committed_at: Timestamp::ZERO,
        })
        .await
        .expect("idle compaction patch");
    assert!(!patch.retry_after_checkpoint);
    let patch = patch.patch;
    let state = patch.state.expect("idle summary state").into_state();
    assert_eq!(
        state.value["purpose"],
        SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE
    );
    assert_eq!(
        patch.usage[0].provenance.purpose.as_deref(),
        Some(SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE)
    );
    assert_eq!(
        patch.usage[0].provenance.attempt_purpose,
        Some(ProviderAttemptPurpose::IdleCompaction)
    );
    let projection = coordinator
        .project(&HistoryView {
            session: SessionId::new("s"),
            turn: TurnId::new("next"),
            history: Arc::from(history.clone()),
            active_history_start: history.len(),
            state: Some(state),
        })
        .await
        .expect("idle summary projects");
    assert_eq!(projection.omit_prefix, 8);
    assert_eq!(projection.provenance[0].covers.len(), 8);
    assert_eq!(history.len(), 12, "canonical history remains complete");
}

#[tokio::test]
async fn idle_compaction_reduces_follow_up_input_to_prior_summary_and_delta() {
    #[derive(Debug, Default)]
    struct RecordingSummary {
        lengths: Mutex<Vec<usize>>,
    }

    #[async_trait]
    impl SummaryModel for RecordingSummary {
        fn id(&self) -> &str {
            "recording-summary"
        }

        fn revision(&self) -> RegistryRevision {
            RegistryRevision::new("recording-summary-v1")
        }

        async fn summarize(
            &self,
            request: &SummaryModelRequest,
        ) -> Result<SummaryModelResponse, RuntimeError> {
            self.lengths.lock().unwrap().push(request.messages.len());
            Ok(SummaryModelResponse {
                attachments: Vec::new(),
                text: "bounded summary".into(),
                usage: UsageDelta::new(),
            })
        }
    }

    let model = Arc::new(RecordingSummary::default());
    let coordinator = SemanticSummaryCoordinator::new(
        Arc::new(MemoryArtifacts::default()),
        model.clone(),
        SemanticSummaryPolicy {
            retain_user_tokens: 14,
            retain_exchange_tokens: Some(12),
            input_budget_tokens: 100_000,
            ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
        },
    )
    .unwrap();
    let first_history = history(6);
    let first = coordinator
        .after_idle_compaction(&TurnCommitView {
            session: SessionId::new("s"),
            turn: TurnId::new("idle-1"),
            finish: TurnFinish::Completed,
            provider_error_kind: None,
            visible_output: false,
            history: Arc::from(first_history.clone()),
            state: None,
            usage: Arc::from([]),
            started_at: Timestamp::ZERO,
            planned_input_tokens: None,
            committed_at: Timestamp::ZERO,
        })
        .await
        .unwrap()
        .patch;
    let state = first.state.unwrap().into_state();
    let mut second_history = first_history;
    second_history.extend(history(2));
    let _second = coordinator
        .after_idle_compaction(&TurnCommitView {
            session: SessionId::new("s"),
            turn: TurnId::new("idle-2"),
            finish: TurnFinish::Completed,
            provider_error_kind: None,
            visible_output: false,
            history: Arc::from(second_history),
            state: Some(state),
            usage: Arc::from([]),
            started_at: Timestamp::ZERO,
            planned_input_tokens: None,
            committed_at: Timestamp::ZERO,
        })
        .await
        .unwrap();
    let lengths = model.lengths.lock().unwrap().clone();
    assert_eq!(lengths[0], 8);
    assert!(lengths[1] < 12, "follow-up input should be bounded");
}

#[test]
fn a_policy_without_an_input_budget_is_rejected() {
    let policy = SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"));
    assert_eq!(policy.input_budget_tokens, 0);
    let error = policy.validate().expect_err("a zero budget is not usable");
    assert!(error.to_string().contains("input budget"), "{error}");
}

#[tokio::test]
async fn originals_are_stored_before_a_summary_is_projected() {
    let coordinator = SemanticSummaryCoordinator::new(
        Arc::new(MemoryArtifacts::default()),
        Arc::new(FixedSummary),
        SemanticSummaryPolicy {
            retain_user_tokens: 14,
            retain_exchange_tokens: Some(12),
            input_budget_tokens: 100_000,
            ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
        },
    )
    .unwrap();
    let history = history(4);
    let commit = coordinator
        .after_commit(&TurnCommitView {
            session: SessionId::new("s"),
            turn: TurnId::new("t4"),
            finish: TurnFinish::Completed,
            provider_error_kind: None,
            visible_output: true,
            history: Arc::from(history.clone()),
            state: None,
            usage: Arc::from([]),
            started_at: Timestamp::ZERO,
            planned_input_tokens: Some(99_000),
            committed_at: Timestamp::ZERO,
        })
        .await
        .unwrap();
    assert_eq!(commit.usage.len(), 1);
    assert_eq!(
        commit.usage[0].provenance.purpose.as_deref(),
        Some(SEMANTIC_SUMMARY_PURPOSE)
    );
    assert_eq!(commit.usage[0].provenance.attempt_purpose, None);
    let state = commit.state.unwrap().into_state();
    assert_eq!(
        state.sensitivity,
        agent_runtime_core::store::SessionStateSensitivity::Sensitive
    );

    let mut active_history = history;
    let active_start = active_history.len();
    active_history.push(Message::user("new request"));
    let projection = coordinator
        .project(&HistoryView {
            session: SessionId::new("s"),
            turn: TurnId::new("t5"),
            history: Arc::from(active_history),
            active_history_start: active_start,
            state: Some(state),
        })
        .await
        .unwrap();
    assert_eq!(projection.omit_prefix, 4);
    assert_eq!(projection.summaries.len(), 1);
    assert_eq!(projection.provenance[0].covers.len(), 4);
    assert!(projection.provenance[0].source_artifact.is_some());
}

#[cfg(feature = "lcm")]
#[tokio::test]
async fn schema_v1_writer_remains_legacy_decodable_for_both_purposes() {
    use super::super::legacy_semantic_summary::decode_legacy_semantic_summary;

    let coordinator = pressure_coordinator(100_000);
    let canonical = history(6);
    for purpose in [
        SEMANTIC_SUMMARY_PURPOSE,
        SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE,
    ] {
        let patch = coordinator
            .summarize(
                &TurnCommitView {
                    session: SessionId::new("s"),
                    turn: TurnId::new("t"),
                    finish: TurnFinish::Completed,
                    provider_error_kind: None,
                    visible_output: false,
                    history: Arc::from(canonical.clone()),
                    state: None,
                    usage: Arc::from([]),
                    started_at: Timestamp::ZERO,
                    planned_input_tokens: Some(99_000),
                    committed_at: Timestamp::ZERO,
                },
                purpose,
                if purpose == SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE {
                    SummaryReason::Idle
                } else {
                    SummaryReason::AfterTurn
                },
                None,
                None,
                &CharRatioSizer::new(),
            )
            .await
            .unwrap();
        if purpose == SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE {
            let protected = protected_summary_from_patch(&patch).unwrap().unwrap();
            assert_eq!(protected.purpose, purpose);
            assert_eq!(protected.usage, patch.usage[0].delta);
        }
        let persisted = patch.state.unwrap().into_state();
        let decoded = decode_legacy_semantic_summary(&persisted, patch.usage[0].delta.clone())
            .expect("the coordinator writes importable schema v1");
        decoded
            .validate_for_import(&SessionId::new("s"), &canonical)
            .unwrap();
        let protected =
            protected_semantic_summary_from_state(&persisted, decoded.usage.clone()).unwrap();
        assert_eq!(decoded.body.as_str(), protected.body.as_str());
        assert_eq!(
            Some(decoded.source_artifact.clone()),
            protected.source_artifact
        );
        assert_eq!(decoded.summary_revision, protected.summary_revision);
        assert_eq!(decoded.purpose, purpose);
        assert_eq!(decoded.schema_version, 1);
        assert_eq!(decoded.omit_prefix, 8);
        // Compare the serialized state with the pin-line schema, including
        // the unchanged ArtifactRef representation and optional metadata.
        let expected = serde_json::json!({
            "schema_version": 1,
            "policy_revision": "policy-v1",
            "omit_prefix": 8,
            "source_fingerprint": decoded.source_fingerprint,
            "source_artifact": decoded.source_artifact,
            "summary": "Earlier turns established the implementation constraints.",
            "summary_revision": decoded.summary_revision,
            "model_id": "summary-model",
            "model_revision": "summary-model-v1",
            "purpose": purpose,
            "sensitivity": "sensitive",
        });
        assert_eq!(
            serde_json::to_vec(&persisted.value).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );

        for path in [
            vec![],
            vec!["source_artifact"],
            vec!["source_artifact", "digest"],
            vec!["source_artifact", "provenance"],
        ] {
            let mut invalid = persisted.clone();
            let mut value = &mut invalid.value;
            for key in path {
                value = &mut value[key];
            }
            value["unexpected"] = serde_json::json!(true);
            assert!(decode_legacy_semantic_summary(&invalid, UsageDelta::new()).is_err());
            assert!(protected_semantic_summary_from_state(&invalid, UsageDelta::new()).is_err());
        }
    }
}

#[tokio::test]
async fn live_pipeline_projects_only_a_validated_summary_and_exact_recent_suffix() {
    let artifacts = Arc::new(MemoryArtifacts::default());
    let coordinator = Arc::new(
        SemanticSummaryCoordinator::new(
            artifacts.clone(),
            Arc::new(FixedSummary),
            SemanticSummaryPolicy {
                retain_user_tokens: 14,
                retain_exchange_tokens: Some(12),
                input_budget_tokens: 60,
                max_summary_percent: 40,
                ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
            },
        )
        .unwrap(),
    );
    let scripts = (0..5)
        .map(|index| {
            ScriptedStream::new(vec![
                ProviderStreamEvent::TextDelta {
                    text: format!("answer {index}"),
                },
                ProviderStreamEvent::Finish {
                    reason: FinishReason::Stop,
                },
            ])
        })
        .collect();
    let provider = Arc::new(FakeProvider::new(
        "fake",
        Capabilities::basic_streaming(),
        scripts,
    ));
    let runtime = RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(128_000, 128_000, 4_096),
        ))
        .provider(provider.clone())
        .history_projector(coordinator.clone())
        .turn_commit_hook(coordinator)
        .build()
        .unwrap();
    let session = runtime.start_session(StartSession::new()).await.unwrap();

    for index in 0..5 {
        session
            .run(UserInput::text(format!("request {index}")))
            .await
            .unwrap();
    }

    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    let projected = &requests[4].messages;
    assert_eq!(
        projected
            .iter()
            .map(|message| (message.role, message.joined_text()))
            .collect::<Vec<_>>(),
        vec![
            (
                Role::System,
                "Earlier turns established the implementation constraints.".into(),
            ),
            (Role::User, "request 2".into()),
            (Role::Assistant, "answer 2".into()),
            (Role::User, "request 3".into()),
            (Role::Assistant, "answer 3".into()),
            (Role::User, "request 4".into()),
        ]
    );

    let snapshot = session.snapshot();
    let projected_manifest = &snapshot.manifests[4].manifest;
    assert_eq!(projected_manifest.summaries.len(), 1);
    assert_eq!(
        projected_manifest.summaries[0]
            .covered
            .iter()
            .map(|segment| segment.as_str())
            .collect::<Vec<_>>(),
        vec!["history:0", "history:1", "history:2", "history:3"]
    );
    assert_eq!(
        snapshot
            .usage
            .records()
            .iter()
            .filter(|record| record.source == UsageSource::SemanticSummary)
            .count(),
        2
    );
    assert_eq!(
        artifacts
            .values
            .lock()
            .expect("artifact store poisoned")
            .len(),
        2
    );
}

#[derive(Debug)]
struct FailingSummary;

#[async_trait]
impl SummaryModel for FailingSummary {
    fn id(&self) -> &str {
        "failing"
    }

    fn revision(&self) -> RegistryRevision {
        RegistryRevision::new("failing-v1")
    }

    async fn summarize(
        &self,
        _request: &SummaryModelRequest,
    ) -> Result<SummaryModelResponse, RuntimeError> {
        Err(RuntimeError::internal("summary unavailable"))
    }
}

#[tokio::test]
async fn a_failed_summary_falls_back_without_mutating_state() {
    let coordinator = SemanticSummaryCoordinator::new(
        Arc::new(MemoryArtifacts::default()),
        Arc::new(FailingSummary),
        SemanticSummaryPolicy {
            retain_user_tokens: 14,
            retain_exchange_tokens: Some(12),
            input_budget_tokens: 100_000,
            ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
        },
    )
    .unwrap();
    let patch = coordinator
        .after_commit(&TurnCommitView {
            session: SessionId::new("s"),
            turn: TurnId::new("t4"),
            finish: TurnFinish::Completed,
            provider_error_kind: None,
            visible_output: true,
            history: Arc::from(history(4)),
            state: None,
            usage: Arc::from([]),
            started_at: Timestamp::ZERO,
            planned_input_tokens: Some(99_000),
            committed_at: Timestamp::ZERO,
        })
        .await
        .unwrap();
    assert!(patch.state.is_none());
    assert!(patch.usage[0].provenance.failed);
    assert!(matches!(
        patch.events.as_slice(),
        [HarnessEvent::SemanticSummaryFallback { reason }]
            if reason == "summary_model_unavailable"
    ));
    assert!(matches!(
        patch.events.into_iter().next().unwrap().into_runtime_event(),
        agent_runtime_core::event::RuntimeEvent::Downgrade { capability, detail }
            if capability == "semantic_summary" && detail == "summary_model_unavailable"
    ));
}

fn runtime_with_coordinator(
    coordinator: Arc<SemanticSummaryCoordinator>,
) -> crate::runtime::Runtime {
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(128_000, 128_000, 4_096),
        ))
        .provider(Arc::new(FakeProvider::text_reply("ok")))
        .history_projector(coordinator.clone())
        .turn_commit_hook(coordinator)
        .build()
        .expect("runtime with semantic summary")
}

#[tokio::test]
async fn session_idle_compaction_is_busy_when_a_user_turn_owns_admission() {
    let coordinator = Arc::new(pressure_coordinator(100_000_000));
    let runtime = runtime_with_coordinator(coordinator);
    let session = runtime
        .start_session(StartSession::new().with_history(history(6)))
        .await
        .unwrap();
    let turn = session.send(UserInput::text("user wins")).unwrap();
    assert!(matches!(
        session.try_idle_semantic_compaction().await.unwrap(),
        crate::runtime::SemanticIdleCompactionAdmission::Busy
    ));
    turn.completed().await;
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_idle_compaction_returns_shutdown_after_shutdown_begins() {
    let coordinator = Arc::new(pressure_coordinator(100_000_000));
    let runtime = runtime_with_coordinator(coordinator);
    let session = runtime
        .start_session(StartSession::new().with_history(history(6)))
        .await
        .unwrap();
    session.shutdown().await.unwrap();
    assert!(matches!(
        session.try_idle_semantic_compaction().await.unwrap(),
        crate::runtime::SemanticIdleCompactionAdmission::Shutdown
    ));
}
mod session_tests {
    use super::*;
    use agent_runtime_core::store::{SessionSnapshot, SessionStore};
    use tokio::sync::Notify;

    #[derive(Debug)]
    struct FailingSessionStore;

    #[async_trait]
    impl SessionStore for FailingSessionStore {
        async fn load(
            &self,
            _session: &SessionId,
        ) -> Result<Option<SessionSnapshot>, RuntimeError> {
            Ok(None)
        }

        async fn save(&self, _snapshot: &SessionSnapshot) -> Result<(), RuntimeError> {
            Err(RuntimeError::conflict(
                "injected idle-compaction persistence failure",
            ))
        }
    }

    #[derive(Debug)]
    struct BlockingSummary {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl SummaryModel for BlockingSummary {
        fn id(&self) -> &str {
            "blocking-summary"
        }

        fn revision(&self) -> RegistryRevision {
            RegistryRevision::new("blocking-summary-v1")
        }

        async fn summarize(
            &self,
            _request: &SummaryModelRequest,
        ) -> Result<SummaryModelResponse, RuntimeError> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(SummaryModelResponse {
                attachments: Vec::new(),
                text: "summary committed before the queued user turn".into(),
                usage: UsageDelta::new(),
            })
        }
    }

    fn runtime_with_coordinator_and_store(
        coordinator: Arc<SemanticSummaryCoordinator>,
        store: Arc<dyn SessionStore>,
    ) -> crate::runtime::Runtime {
        RuntimeBuilder::new(ModelId::new("fake"))
            .model_profile(ResolvedModelProfile::explicit(
                "fake",
                ModelId::new("fake"),
                ModelLimits::new(128_000, 128_000, 4_096),
            ))
            .provider(Arc::new(FakeProvider::text_reply("ok")))
            .session_store(store)
            .history_projector(coordinator.clone())
            .turn_commit_hook(coordinator)
            .build()
            .expect("runtime with semantic summary and session store")
    }

    #[tokio::test]
    async fn session_idle_compaction_returns_protected_summary_and_preserves_history() {
        let coordinator = Arc::new(pressure_coordinator(100_000_000));
        let runtime = runtime_with_coordinator(coordinator);
        let session = runtime
            .start_session(StartSession::new().with_history(history(6)))
            .await
            .unwrap();
        let before = session.history();
        let result = session.try_idle_semantic_compaction().await.unwrap();
        let summary = match result {
            crate::runtime::SemanticIdleCompactionAdmission::Accepted {
                summary: Some(summary),
                fallback_reason: None,
                usage,
            } => {
                assert_eq!(
                    usage,
                    UsageDelta::new()
                        .with(CounterKind::InputUncached, 10)
                        .with(CounterKind::Output, 5)
                );
                summary
            }
            other => panic!("unexpected idle result: {other:?}"),
        };
        assert_eq!(summary.purpose, SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE);
        assert_eq!(
            summary.usage,
            UsageDelta::new()
                .with(CounterKind::InputUncached, 10)
                .with(CounterKind::Output, 5)
        );
        assert!(summary.body.as_str().contains("Earlier turns"));
        assert_eq!(session.history(), before);
        let snapshot = session.snapshot();
        let records = snapshot.usage.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].source, UsageSource::SemanticSummary);
        assert_eq!(
            records[0].provenance.purpose.as_deref(),
            Some(SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE)
        );
        assert_eq!(
            session.snapshot().extension_state[SEMANTIC_SUMMARY_COMPONENT_ID].value["purpose"],
            SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE
        );
        assert!(matches!(
            session.try_idle_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Busy
        ));
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn manual_compaction_repeats_within_an_attempted_idle_interval() {
        let coordinator = Arc::new(pressure_coordinator(100_000_000));
        let runtime = runtime_with_coordinator(coordinator);
        let session = runtime
            .start_session(StartSession::new().with_history(history(6)))
            .await
            .unwrap();
        assert!(matches!(
            session.try_idle_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Accepted {
                summary: Some(_),
                ..
            }
        ));
        assert!(matches!(
            session.try_idle_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Busy
        ));
        assert!(matches!(
            session.try_manual_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Accepted { .. }
        ));
        // The manual attempt leaves the interval attempted.
        assert!(matches!(
            session.try_idle_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Busy
        ));
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn protected_summary_state_restores_only_at_a_matching_idle_boundary() {
        let coordinator = Arc::new(pressure_coordinator(100_000_000));
        let runtime = runtime_with_coordinator(coordinator);
        let session_id = SessionId::new("protected-summary-restore");
        let canonical_history = history(6);
        let source = runtime
            .start_session(StartSession::create(
                session_id.clone(),
                canonical_history.clone(),
            ))
            .await
            .unwrap();
        let result = source.try_idle_semantic_compaction().await.unwrap();
        assert!(matches!(
            result,
            crate::runtime::SemanticIdleCompactionAdmission::Accepted {
                summary: Some(_),
                ..
            }
        ));
        let persisted = source.snapshot().extension_state[SEMANTIC_SUMMARY_COMPONENT_ID].clone();
        source.shutdown().await.unwrap();

        let resumed = runtime
            .start_session(StartSession::create(session_id, canonical_history))
            .await
            .unwrap();
        assert!(
            !resumed
                .snapshot()
                .extension_state
                .contains_key(SEMANTIC_SUMMARY_COMPONENT_ID)
        );

        let mut persisted = persisted;
        persisted.revision = RegistryRevision::new("earlier-summary-component");
        for (field, value, expected_error) in [
            (
                "schema_version",
                serde_json::json!(999),
                "failed validation",
            ),
            ("omit_prefix", serde_json::json!(1000), "no longer matches"),
            ("omit_prefix", serde_json::json!(1), "no longer matches"),
            (
                "summary",
                serde_json::json!("tampered summary"),
                "revision failed",
            ),
            (
                "summary_revision",
                serde_json::json!("wrong-body-revision"),
                "revision failed",
            ),
        ] {
            let mut invalid = persisted.clone();
            invalid.value[field] = value;
            let error = resumed
                .restore_semantic_summary_if_absent(invalid)
                .unwrap_err();
            assert!(error.to_string().contains(expected_error), "{error}");
            assert!(
                resumed
                    .extension_state(SEMANTIC_SUMMARY_COMPONENT_ID)
                    .is_none()
            );
        }
        let mut wrong_session = persisted.clone();
        wrong_session.value["source_artifact"]["provenance"]["session"] =
            serde_json::json!("another-session");
        assert!(
            resumed
                .restore_semantic_summary_if_absent(wrong_session)
                .unwrap_err()
                .to_string()
                .contains("another session")
        );

        let mut wrong_source = persisted.clone();
        wrong_source.value["source_fingerprint"] =
            serde_json::json!(Fingerprint::of(b"different source"));
        let decoded: SemanticSummaryState =
            serde_json::from_value(wrong_source.value.clone()).unwrap();
        wrong_source.value["summary_revision"] = serde_json::json!(RegistryRevision::from_content(
            [
                decoded.source_fingerprint.as_str(),
                decoded.model_revision.as_str(),
                decoded.purpose.as_str(),
                decoded.summary.as_str(),
            ]
            .join("\n")
        ));
        assert!(
            resumed
                .restore_semantic_summary_if_absent(wrong_source)
                .unwrap_err()
                .to_string()
                .contains("no longer matches")
        );

        for busy in 0..3 {
            match busy {
                0 => resumed.inner().turns.lock().unwrap().count = 1,
                1 => resumed
                    .inner()
                    .user_submission_pending
                    .store(1, std::sync::atomic::Ordering::Release),
                _ => resumed
                    .inner()
                    .cache_active
                    .store(1, std::sync::atomic::Ordering::Release),
            }
            assert!(
                resumed
                    .restore_semantic_summary_if_absent(persisted.clone())
                    .unwrap_err()
                    .to_string()
                    .contains("idle live session")
            );
            resumed.inner().turns.lock().unwrap().count = 0;
            resumed
                .inner()
                .user_submission_pending
                .store(0, std::sync::atomic::Ordering::Release);
            resumed
                .inner()
                .cache_active
                .store(0, std::sync::atomic::Ordering::Release);
        }
        assert!(
            resumed
                .restore_semantic_summary_if_absent(persisted.clone())
                .unwrap()
        );
        assert_eq!(
            resumed.snapshot().extension_state[SEMANTIC_SUMMARY_COMPONENT_ID],
            persisted
        );
        assert!(
            !resumed
                .restore_semantic_summary_if_absent(persisted)
                .unwrap()
        );
        let mut outdated = resumed
            .extension_state(SEMANTIC_SUMMARY_COMPONENT_ID)
            .unwrap();
        outdated.revision = RegistryRevision::new("outdated");
        outdated.value = serde_json::Value::Null;
        assert!(
            !resumed
                .restore_semantic_summary_if_absent(outdated)
                .unwrap()
        );
        resumed.cancel_session(agent_runtime_core::cancel::CancelReason::UserRequested);
        assert!(
            resumed
                .restore_semantic_summary_if_absent(
                    resumed
                        .extension_state(SEMANTIC_SUMMARY_COMPONENT_ID)
                        .unwrap()
                )
                .is_err()
        );
        resumed.shutdown().await.unwrap();
        assert!(
            resumed
                .restore_semantic_summary_if_absent(
                    resumed
                        .extension_state(SEMANTIC_SUMMARY_COMPONENT_ID)
                        .unwrap()
                )
                .is_err()
        );
    }

    #[tokio::test]
    async fn idle_gate_remains_owned_when_a_user_turn_arrives_after_admission() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let coordinator = Arc::new(
            SemanticSummaryCoordinator::new(
                Arc::new(MemoryArtifacts::default()),
                Arc::new(BlockingSummary {
                    started: started.clone(),
                    release: release.clone(),
                }),
                SemanticSummaryPolicy {
                    retain_user_tokens: 14,
                    retain_exchange_tokens: Some(12),
                    input_budget_tokens: 100_000,
                    ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
                },
            )
            .unwrap(),
        );
        let runtime = runtime_with_coordinator(coordinator);
        let session = runtime
            .start_session(StartSession::new().with_history(history(6)))
            .await
            .unwrap();
        let idle_session = session.clone();
        let idle = tokio::spawn(async move { idle_session.try_idle_semantic_compaction().await });
        started.notified().await;

        // The idle attempt has already claimed the turn gate. The user is
        // accepted into the next turn interval but cannot alter the canonical
        // boundary or summary input until idle persistence completes.
        let user = session
            .send(UserInput::text("queued after idle admission"))
            .unwrap();
        release.notify_one();
        let result = idle.await.unwrap().unwrap();
        user.completed().await;

        let summary = match result {
            crate::runtime::SemanticIdleCompactionAdmission::Accepted {
                summary: Some(summary),
                fallback_reason: None,
                ..
            } => summary,
            other => panic!("unexpected idle result: {other:?}"),
        };
        assert_eq!(summary.omit_prefix, 8);
        assert_eq!(session.history().len(), 14);
        assert_eq!(
            session.snapshot().extension_state[SEMANTIC_SUMMARY_COMPONENT_ID].value["omit_prefix"],
            8
        );
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_idle_compaction_failure_has_no_state_mutation_or_retry() {
        let coordinator = Arc::new(
            SemanticSummaryCoordinator::new(
                Arc::new(MemoryArtifacts::default()),
                Arc::new(FailingSummary),
                SemanticSummaryPolicy {
                    retain_user_tokens: 14,
                    retain_exchange_tokens: Some(12),
                    input_budget_tokens: 100_000,
                    ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
                },
            )
            .unwrap(),
        );
        let runtime = runtime_with_coordinator(coordinator);
        let session = runtime
            .start_session(StartSession::new().with_history(history(6)))
            .await
            .unwrap();
        let before = session.snapshot();
        let result = session.try_idle_semantic_compaction().await.unwrap();
        assert!(matches!(
            result,
            crate::runtime::SemanticIdleCompactionAdmission::Accepted {
                summary: None,
                fallback_reason: Some(reason),
                ..
            } if reason == "summary_model_unavailable"
        ));
        let after = session.snapshot();
        assert_eq!(after.history, before.history);
        assert!(
            !after
                .extension_state
                .contains_key(SEMANTIC_SUMMARY_COMPONENT_ID)
        );
        assert!(matches!(
            session.try_idle_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Busy
        ));
        // An explicit retry reaches the summary model again.
        assert!(matches!(
            session.try_manual_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Accepted {
                summary: None,
                fallback_reason: Some(reason),
                ..
            } if reason == "summary_model_unavailable"
        ));
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn manual_compaction_is_refused_while_another_is_in_flight() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let coordinator = Arc::new(
            SemanticSummaryCoordinator::new(
                Arc::new(MemoryArtifacts::default()),
                Arc::new(BlockingSummary {
                    started: started.clone(),
                    release: release.clone(),
                }),
                SemanticSummaryPolicy {
                    retain_user_tokens: 14,
                    retain_exchange_tokens: Some(12),
                    input_budget_tokens: 100_000,
                    ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
                },
            )
            .unwrap(),
        );
        let runtime = runtime_with_coordinator(coordinator);
        let session = runtime
            .start_session(StartSession::new().with_history(history(6)))
            .await
            .unwrap();
        let idle_session = session.clone();
        let idle = tokio::spawn(async move { idle_session.try_idle_semantic_compaction().await });
        started.notified().await;
        assert!(matches!(
            session.try_manual_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Busy
        ));
        release.notify_one();
        assert!(matches!(
            idle.await.unwrap().unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Accepted {
                summary: Some(_),
                ..
            }
        ));
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_idle_compaction_persistence_failure_rolls_back_state_and_usage() {
        let coordinator = Arc::new(pressure_coordinator(100_000_000));
        let runtime =
            runtime_with_coordinator_and_store(coordinator, Arc::new(FailingSessionStore));
        let session = runtime
            .start_session(StartSession::new().with_history(history(6)))
            .await
            .unwrap();
        let before = session.snapshot();
        let error = session
            .try_idle_semantic_compaction()
            .await
            .expect_err("idle persistence must fail");
        assert!(error.to_string().contains("persistence failure"));
        let after = session.snapshot();
        assert_eq!(after.history, before.history);
        assert_eq!(after.usage, before.usage);
        assert_eq!(after.extension_state, before.extension_state);
        assert!(matches!(
            session.try_idle_semantic_compaction().await.unwrap(),
            crate::runtime::SemanticIdleCompactionAdmission::Busy
        ));
        let _ = session.shutdown().await;
    }
}

#[test]
fn latest_parallel_batch_survives_a_closing_answer_and_an_oversized_result() {
    use agent_runtime_core::content::{ToolCall, ToolResultBlock};
    use agent_runtime_core::ids::ToolCallId;
    let mut messages = history(2);
    messages.push(Message::user("latest"));
    let ids = [ToolCallId::new("a"), ToolCallId::new("b")];
    messages.push(Message::assistant(
        ids.iter()
            .map(|id| {
                ContentPart::ToolCall(ToolCall {
                    id: id.clone(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                })
            })
            .collect(),
    ));
    let policy = SemanticSummaryPolicy {
        retain_user_tokens: 13,
        retain_exchange_tokens: Some(1),
        ..pressure_coordinator(100_000).policy
    };
    for id in ids.into_iter().rev() {
        assert!(select(&messages, None, &policy, &CharRatioSizer::new()).is_none());
        messages.push(Message::tool_result(ToolResultBlock {
            call_id: id,
            name: "read".into(),
            content: vec![ContentPart::text("x".repeat(1000))],
            is_error: false,
        }));
    }
    messages.push(Message::text(Role::Assistant, "done"));
    let cut = select(&messages, None, &policy, &CharRatioSizer::new()).unwrap();
    assert_eq!(cut.prefix, 4);
    assert_eq!(cut.users, vec![2]);
    assert!(cut.omits(0));
}

#[tokio::test]
async fn old_saved_v1_projects_and_extends_even_with_a_larger_user_allowance() {
    let mut coordinator = pressure_coordinator(100_000);
    coordinator.policy.retain_user_tokens = 20_000;
    let canonical = history(3);
    let source = serde_json::to_vec(&canonical[..2]).unwrap();
    let hash = Fingerprint::of(&source);
    let session = SessionId::new("old");
    let artifact = MemoryArtifacts::default()
        .put(ArtifactWrite {
            bytes: source,
            media_type: "application/json".into(),
            sensitivity: ArtifactSensitivity::Sensitive,
            retention: ArtifactRetention::Session,
            provenance: ArtifactProvenance::new(session.clone(), SEMANTIC_SUMMARY_PURPOSE),
            idempotency_key: "old".into(),
        })
        .await
        .unwrap();
    let revision = RegistryRevision::from_content(format!(
        "{}\nsummary-model-v1\ncontext.semantic_summary\nold notes",
        hash.as_str()
    ));
    let state = VersionedSessionState {
        revision: RegistryRevision::new("old-policy:old-writer:summary-model-v1"),
        sensitivity: SessionStateSensitivity::Sensitive,
        value: serde_json::json!({
            "schema_version":1,"policy_revision":"old-policy","omit_prefix":2,"source_fingerprint":hash,"source_artifact":artifact,"summary":"old notes","summary_revision":revision,
            "model_id":"old-writer","model_revision":"summary-model-v1","purpose":"context.semantic_summary","sensitivity":"sensitive"
        }),
    };
    let projection = coordinator
        .project(&HistoryView {
            session: session.clone(),
            turn: TurnId::new("next"),
            active_history_start: 4,
            history: canonical.into(),
            state: Some(state.clone()),
        })
        .await
        .unwrap();
    assert_eq!(projection.omit_prefix, 2);
    assert!(projection.retained_users.is_empty());
    assert!(
        matches!(&projection.summaries[0].content,FragmentContent::Text(text) if text=="old notes")
    );
    let next = coordinator
        .after_commit(&TurnCommitView {
            session,
            state: Some(state),
            ..commit_view(ledger(&[95_000]))
        })
        .await
        .unwrap();
    let saved = decode(&next.state.unwrap().into_state()).unwrap();
    assert!(saved.omit_prefix > 2 && saved.omitted(0));
    assert_eq!(saved.model_id, "summary-model");
}

#[tokio::test]
async fn retry_requires_a_full_five_percent_and_a_new_boundary() {
    let mut coordinator = pressure_coordinator(100_001);
    coordinator.model = Arc::new(FailingSummary);
    let mut view = commit_view(vec![]);
    view.planned_input_tokens = Some(86_000);
    view.usage = coordinator
        .summarize(
            &view,
            SEMANTIC_SUMMARY_PURPOSE,
            SummaryReason::InsideTurn,
            Some(10),
            None,
            &CharRatioSizer::new(),
        )
        .await
        .unwrap()
        .usage
        .into();
    assert_eq!(coordinator.next_attempt(&view, 91_001), None);
    view.history = history(7).into();
    assert_eq!(coordinator.next_attempt(&view, 91_000), None);
    assert_eq!(coordinator.next_attempt(&view, 91_001), Some(2));
    view.turn = TurnId::new("next");
    assert_eq!(coordinator.next_attempt(&view, 86_000), Some(1));
}

#[tokio::test]
async fn large_summary_usage_is_reported_but_attachment_and_joint_limits_are_enforced() {
    #[derive(Debug)]
    struct Files;
    #[async_trait]
    impl SummaryModel for Files {
        fn id(&self) -> &str {
            "files"
        }
        fn revision(&self) -> RegistryRevision {
            RegistryRevision::new("v1")
        }
        async fn summarize(
            &self,
            _: &SummaryModelRequest,
        ) -> Result<SummaryModelResponse, RuntimeError> {
            Ok(SummaryModelResponse {
                text: "notes".into(),
                attachments: vec![SummaryAttachment {
                    label: "a".into(),
                    text: "x".repeat(200),
                }],
                usage: UsageDelta::new().with(CounterKind::InputUncached, 150_000),
            })
        }
    }
    let mut coordinator = pressure_coordinator(1_000);
    coordinator.model = Arc::new(Files);
    assert!(summarized(&coordinator, ledger(&[999])).await);
    coordinator.policy.max_summary_percent = 5;
    assert!(!summarized(&coordinator, ledger(&[999])).await);
    coordinator.policy.max_summary_percent = 15;
    coordinator.policy.max_attachment_chars = 200;
    assert!(!summarized(&coordinator, ledger(&[999])).await);
    coordinator.policy.max_attachment_chars = 201;
    coordinator.policy.max_attachments = 0;
    assert!(!summarized(&coordinator, ledger(&[999])).await);
}

#[path = "verification_tests.rs"]
mod verification_tests;
