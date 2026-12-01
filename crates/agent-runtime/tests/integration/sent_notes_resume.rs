//! A closing note kept where it was sent survives a host restart.
//!
//! On a provider that renders system notes in place, the runtime keeps each
//! note that closed a request right before the response to it, so every
//! later request repeats the earlier bytes. The record of those notes must
//! come back on resume even from a host whose ordinary session store keeps
//! only redaction-safe state, and it must still match the response after the
//! snapshot's JSON round trip; otherwise the first request after resume
//! rewrites the conversation from the earliest note.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use agent_runtime::context::{
    CacheClass, ContextFragment, ContextLane, ContextPosition, FragmentContent, FragmentKind,
    FragmentSource, ProviderCacheCapability, Sensitivity,
};
use agent_runtime::core::catalog::{ModelLimits, ResolvedModelProfile};
use agent_runtime::core::provider::{
    CacheEndpointIdentity, CacheEvidenceCapabilities, PromptCacheControl, ProviderCacheBehavior,
    ProviderCacheContract, TrailingSystemPlacement,
};
use agent_runtime::core::store::{SessionSnapshot, SessionStateSensitivity, SessionStore};
use agent_runtime::harness::{ComponentDescriptor, ContextContributor, ContextPatch, ContextView};
use agent_runtime::prelude::*;
use agent_runtime::provider::fake::{FakeProvider, ScriptedStream, tool_call_fragments};
use agent_runtime::registry::RegistryRevision;
use agent_runtime::runtime::{RuntimeBuilder, SessionHandle, StartSession};

const NOTICE: &str = "About 2,000 input tokens remain.";

#[derive(Debug)]
struct Probe;

#[async_trait]
impl LegacyTool for Probe {
    fn name(&self) -> &str {
        "probe"
    }
    fn description(&self) -> &str {
        "Returns a fixed value."
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object", "additionalProperties": false})
    }
    fn effects(&self) -> ToolEffects {
        ToolEffects::new(vec![])
    }
    async fn invoke_legacy(
        &self,
        _arguments: Value,
        _ctx: &InvocationContext,
    ) -> Result<ToolOutcome, RuntimeError> {
        Ok(ToolOutcome::text("probed"))
    }
}

/// Closes every request with the same public notice.
#[derive(Debug)]
struct Notice;

#[async_trait]
impl ContextContributor for Notice {
    fn descriptor(&self) -> ComponentDescriptor {
        ComponentDescriptor::new("test.notice", RegistryRevision::new("notice-1"))
    }

    async fn contribute(&self, _view: &ContextView) -> Result<ContextPatch, RuntimeError> {
        Ok(ContextPatch::new(vec![
            ContextFragment::new(
                "test.notice",
                FragmentKind::Continuation,
                FragmentSource::Host,
                RegistryRevision::from_content(NOTICE),
                FragmentContent::Text(NOTICE.into()),
            )
            .with_position(ContextPosition::new(ContextLane::TailContext, 0))
            .with_cache_class(CacheClass::Ephemeral)
            .with_sensitivity(Sensitivity::Public),
        ]))
    }
}

/// Keeps one JSON record per session and, like a host's plaintext store,
/// drops every extension state not marked redaction-safe.
#[derive(Debug, Default)]
struct PlaintextStore {
    latest: Mutex<Option<String>>,
}

#[async_trait]
impl SessionStore for PlaintextStore {
    async fn load(&self, _id: &SessionId) -> Result<Option<SessionSnapshot>, RuntimeError> {
        Ok(self
            .latest
            .lock()
            .expect("store lock")
            .as_deref()
            .map(|json| serde_json::from_str(json).expect("stored snapshot parses")))
    }

    async fn save(&self, snapshot: &SessionSnapshot) -> Result<(), RuntimeError> {
        let mut snapshot = snapshot.clone();
        snapshot
            .extension_state
            .retain(|_, state| state.sensitivity == SessionStateSensitivity::RedactionSafe);
        *self.latest.lock().expect("store lock") =
            Some(serde_json::to_string(&snapshot).expect("snapshot serializes"));
        Ok(())
    }
}

fn in_place_contract() -> ProviderCacheContract {
    ProviderCacheContract {
        behavior: ProviderCacheBehavior::ImplicitPrefix,
        evidence: CacheEvidenceCapabilities {
            stream: true,
            ..Default::default()
        },
        trailing_system: TrailingSystemPlacement::InPlace,
        ..ProviderCacheContract::default()
    }
}

fn in_place_capabilities() -> Capabilities {
    Capabilities {
        cache: true,
        prompt_cache: PromptCacheControl::Implicit,
        cache_contract: Some(in_place_contract()),
        ..Capabilities::basic_streaming()
    }
}

fn stop(text: &str) -> ScriptedStream {
    ScriptedStream::new(vec![
        ProviderStreamEvent::TextDelta { text: text.into() },
        ProviderStreamEvent::Finish {
            reason: FinishReason::Stop,
        },
    ])
}

/// A signed thinking block and a tool call, then two plain answers.
fn provider() -> Arc<FakeProvider> {
    let mut first = vec![ProviderStreamEvent::ReasoningDelta {
        text: "the probe answers this".into(),
        redacted: false,
        signature: Some("signature-1".into()),
    }];
    first.extend(tool_call_fragments(0, "call-1", "probe", "{}"));
    first.push(ProviderStreamEvent::Finish {
        reason: FinishReason::ToolCalls,
    });
    Arc::new(FakeProvider::new(
        "fake",
        in_place_capabilities(),
        vec![ScriptedStream::new(first), stop("done"), stop("again")],
    ))
}

fn builder(provider: Arc<FakeProvider>, store: Arc<PlaintextStore>) -> RuntimeBuilder {
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(128_000, 128_000, 4_096),
        ))
        .provider(provider)
        .approval(Arc::new(AllowAll))
        .tool(Arc::new(Probe))
        .context_contributor(Arc::new(Notice))
        .cache_endpoint_identity(CacheEndpointIdentity::from_opaque(
            "fixture-endpoint",
            RegistryRevision::new("endpoint-1"),
        ))
        // The host declares caching; the placement comes from the provider.
        .cache_capability(ProviderCacheCapability::from_contract(
            RegistryRevision::new("cache-1"),
            "fake",
            ProviderCacheContract {
                trailing_system: TrailingSystemPlacement::Hoisted,
                ..in_place_contract()
            },
        ))
        .session_store(store)
}

async fn run_turn(session: &SessionHandle, text: &str) -> TurnFinish {
    let mut events = session.subscribe();
    let turn = session.send(UserInput::text(text)).expect("turn starts");
    while let Some(envelope) = events.next().await {
        if envelope.turn.as_ref() != Some(turn.id()) {
            continue;
        }
        if let RuntimeEvent::TurnCompleted { finish, .. } = envelope.payload {
            return finish;
        }
    }
    panic!("the event stream ended before the turn completed");
}

fn notice_positions(request: &ProviderRequest) -> Vec<usize> {
    request
        .messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == Role::System && message.joined_text() == NOTICE)
        .map(|(index, _)| index)
        .collect()
}

#[tokio::test]
async fn a_kept_note_is_still_in_place_after_a_plaintext_resume() {
    let provider = provider();
    let store = Arc::new(PlaintextStore::default());
    let session = builder(provider.clone(), store.clone())
        .build()
        .expect("runtime builds")
        .start_session(StartSession::new())
        .await
        .expect("session starts");
    let id = session.id().clone();
    assert_eq!(run_turn(&session, "probe it").await, TurnFinish::Completed);
    session.shutdown().await.expect("session shuts down");

    let saved = store.load(&id).await.unwrap().expect("shutdown saved");
    assert!(
        saved
            .extension_state
            .contains_key("runtime.core.sent_notes"),
        "the ledger survives a store that keeps only redaction-safe state"
    );

    let resumed = builder(provider.clone(), store)
        .build()
        .expect("runtime builds")
        .start_session(StartSession::resume(id))
        .await
        .expect("session resumes");
    assert_eq!(run_turn(&resumed, "carry on").await, TurnFinish::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    // The notice closed the first request after the user message, and stays
    // there; unchanged, it is never sent again.
    assert_eq!(notice_positions(&requests[0]), [1]);
    assert_eq!(notice_positions(&requests[1]), [1]);
    assert_eq!(notice_positions(&requests[2]), [1]);
    assert!(
        requests[1].messages[2]
            .content
            .iter()
            .any(|part| matches!(part, ContentPart::Reasoning { .. })),
        "the response carries its thinking"
    );
    assert_eq!(
        requests[2].messages[..requests[1].messages.len()],
        requests[1].messages[..],
        "the resumed request extends the last request before the restart"
    );
}
