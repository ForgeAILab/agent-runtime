//! Resumed sessions project canonical history under the active context policy.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agent_runtime::context::{CompactionPolicy, ContextPolicy, StructuralCompactor};
use agent_runtime::core::catalog::{ModelLimits, ResolvedModelProfile};
use agent_runtime::core::content::{Message, Role, UserInput};
use agent_runtime::core::error::RuntimeError;
use agent_runtime::core::event::{EventEnvelope, RuntimeEvent};
use agent_runtime::core::ids::SessionId;
use agent_runtime::core::observer::EventObserver;
use agent_runtime::core::provider::ModelId;
use agent_runtime::core::store::{SessionSnapshot, SessionStore};
use agent_runtime::provider::fake::FakeProvider;
use agent_runtime::runtime::{RuntimeBuilder, StartSession};
use agent_runtime_registry::RegistryRevision;
use async_trait::async_trait;

#[derive(Debug, Default)]
struct MemorySessionStore {
    snapshots: Mutex<HashMap<String, SessionSnapshot>>,
}

#[async_trait]
impl SessionStore for MemorySessionStore {
    async fn load(&self, id: &SessionId) -> Result<Option<SessionSnapshot>, RuntimeError> {
        Ok(self
            .snapshots
            .lock()
            .expect("session store poisoned")
            .get(id.as_str())
            .cloned())
    }

    async fn save(&self, snapshot: &SessionSnapshot) -> Result<(), RuntimeError> {
        self.snapshots
            .lock()
            .expect("session store poisoned")
            .insert(snapshot.id.as_str().to_owned(), snapshot.clone());
        Ok(())
    }
}

#[derive(Debug, Default)]
struct RecordingObserver(Mutex<Vec<RuntimeEvent>>);

impl EventObserver for RecordingObserver {
    fn observe(&self, event: &EventEnvelope) {
        self.0
            .lock()
            .expect("event log poisoned")
            .push(event.payload.clone());
    }
}

fn profile(context_tokens: u32, max_input_tokens: u32) -> ResolvedModelProfile {
    ResolvedModelProfile::explicit(
        "fake",
        ModelId::new("fake"),
        ModelLimits::new(context_tokens, max_input_tokens, 512),
    )
}

#[tokio::test]
async fn image_window_preserves_the_request_prefix_across_resumes() {
    use agent_runtime::core::catalog::Modality;
    use agent_runtime::core::content::ContentPart;

    let sessions = Arc::new(MemorySessionStore::default());
    let id = SessionId::new("image-window");
    let image = |url: String| ContentPart::Image { url, detail: None };
    let data = "data:image/png;base64,AAAA";
    let history = Message {
        role: Role::User,
        content: vec![image(data.into()); 5],
    };
    // Five large images hit the byte mark early. The smaller images that
    // follow should extend this exact prefix until the count reaches seven.
    let window = agent_runtime::context::ImageWindow {
        inline: 2,
        high: Some(7),
        max_bytes: Some(5 * data.len()),
    };
    let mut start = StartSession::create(id.clone(), vec![history]);
    let mut previous = Vec::new();
    for n in 5..=10 {
        let mut model = profile(100_000, 100_000);
        model.input_modalities.push(Modality::Image);
        let provider = Arc::new(FakeProvider::text_reply("ok"));
        let runtime = RuntimeBuilder::new(ModelId::new("fake"))
            .provider(provider.clone())
            .model_profile(model)
            .context_policy(
                ContextPolicy::new(RegistryRevision::new("1"), 64, 0).with_image_window(window),
            )
            .session_store(sessions.clone())
            .build()
            .unwrap();
        let session = runtime.start_session(start).await.unwrap();
        session
            .run(UserInput {
                parts: vec![image(format!("https://e/{n}"))],
            })
            .await
            .unwrap();
        let messages = provider.requests().remove(0).messages;
        let inline = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|part| matches!(part, ContentPart::Image { .. }))
            .count();
        // The latest user image is exempt until the next request.
        assert_eq!(inline, if n == 10 { 3 } else { n - 3 + 1 });
        if n < 10 {
            assert!(messages.starts_with(&previous));
        }
        previous = messages;
        session.persist().await.unwrap();
        start = StartSession::resume(id.clone());
    }
}

#[tokio::test]
async fn resumed_session_compacts_saved_history_under_a_smaller_context_window() {
    let session_id = SessionId::new("context-window-shrink");
    let sessions = Arc::new(MemorySessionStore::default());
    let old_detail = "old detail ".repeat(3_000);
    let older_history = vec![
        Message::user(format!("older user: {old_detail}")),
        Message::text(Role::Assistant, format!("older assistant: {old_detail}")),
    ];

    // The previous policy shortened both roles to 200 characters. These
    // request-only cuts must not replace the originals on resume.
    let first_provider = Arc::new(FakeProvider::text_reply("first reply"));
    let large_runtime = RuntimeBuilder::new(ModelId::new("fake"))
        .provider(first_provider.clone())
        .compactor(StructuralCompactor::new(CompactionPolicy {
            user_bound_chars: 200,
            assistant_bound_chars: 200,
            ..CompactionPolicy::new(RegistryRevision::new("old-compaction"), 8_000, 6_000)
        }))
        .model_profile(profile(8_192, 8_192))
        .context_policy(ContextPolicy::new(
            RegistryRevision::new("large-window-context"),
            64,
            0,
        ))
        .session_store(sessions.clone())
        .build()
        .expect("large-window runtime builds");
    let large_session = large_runtime
        .start_session(StartSession::create(session_id.clone(), older_history))
        .await
        .expect("large-window session starts");
    large_session
        .run(UserInput::text("initial request"))
        .await
        .expect("large-window turn completes");
    let first = &first_provider.requests()[0].messages;
    for message in &first[..2] {
        assert_eq!(message.joined_text().len(), 200);
    }
    large_session
        .persist()
        .await
        .expect("large session persists");

    // Rebuild the runtime with the newly selected, smaller window and tighter
    // context policy, then resume the same canonical session.
    let provider = Arc::new(FakeProvider::text_reply("resumed reply"));
    let observer = Arc::new(RecordingObserver::default());
    let small_runtime = RuntimeBuilder::new(ModelId::new("fake"))
        .provider(provider.clone())
        .model_profile(profile(512, 512))
        .context_policy(ContextPolicy::new(
            RegistryRevision::new("small-window-context"),
            256,
            0,
        ))
        .compactor(StructuralCompactor::new(CompactionPolicy {
            // This tiny test window cannot hold even one default user excerpt.
            user_bound_chars: 240,
            assistant_bound_chars: 160,
            ..CompactionPolicy::new(RegistryRevision::new("small-window-compaction"), 512, 128)
        }))
        .session_store(sessions)
        .observer(observer.clone())
        .build()
        .expect("small-window runtime builds");
    let resumed_session = small_runtime
        .start_session(StartSession::resume(session_id))
        .await
        .expect("session resumes under the smaller window");
    resumed_session
        .run(UserInput::text("continue with the smaller window"))
        .await
        .expect("resumed turn fits after compaction");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "the resumed turn makes one request");
    let request_messages = requests[0]
        .messages
        .iter()
        .map(Message::joined_text)
        .collect::<Vec<_>>();
    assert!(
        request_messages
            .iter()
            .any(|text| { text.contains("continue with the smaller window") })
    );
    let compacted_older_messages = request_messages
        .iter()
        .filter(|text| text.starts_with("older user:") || text.starts_with("older assistant:"))
        .collect::<Vec<_>>();
    assert_eq!(compacted_older_messages.len(), 2);
    assert_eq!(compacted_older_messages[0].chars().count(), 240);
    assert_eq!(compacted_older_messages[1].chars().count(), 160);
    assert!(
        compacted_older_messages
            .iter()
            .all(|text| text.ends_with("old detail "))
    );

    let events = observer.0.lock().expect("event log poisoned");
    let compacted_at = events
        .iter()
        .position(|event| matches!(event, RuntimeEvent::ContextCompacted { .. }))
        .expect("the smaller-window plan reports compaction");
    let provider_started_at = events
        .iter()
        .position(|event| matches!(event, RuntimeEvent::ProviderAttemptStarted { .. }))
        .expect("the provider request starts");
    assert!(
        compacted_at < provider_started_at,
        "compaction must finish before the provider request starts"
    );
}
