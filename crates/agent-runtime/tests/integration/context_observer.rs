//! Host-supplied prompts and event observers compose with the runtime.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_runtime::core::catalog::{ModelLimits, ResolvedModelProfile};
use agent_runtime::core::event::{EventEnvelope, RuntimeEvent};
use agent_runtime::core::observer::EventObserver;
use agent_runtime::prelude::*;
use agent_runtime::runtime::{RuntimeBuilder, StartSession};

#[derive(Debug, Default)]
struct CompletionObserver(AtomicBool);

impl EventObserver for CompletionObserver {
    fn observe(&self, event: &EventEnvelope) {
        if matches!(event.payload, RuntimeEvent::TurnCompleted { .. }) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

#[tokio::test]
async fn prompt_reaches_provider_and_events_reach_the_observer() {
    let mut prompt = SystemPromptBuilder::new();
    prompt
        .section("HARNESS", "You are a terminal coding assistant.")
        .section("WORKSPACE", "/repo");
    let system_prompt = prompt.build().expect("prompt renders");

    let observer = Arc::new(CompletionObserver::default());
    let provider = Arc::new(FakeProvider::text_reply("done"));
    let runtime = RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(128_000, 128_000, 4_096),
        ))
        .provider(provider.clone())
        .system_prompt(system_prompt.clone())
        .observer(observer.clone())
        .build()
        .expect("runtime builds");

    let session = runtime
        .start_session(StartSession::new())
        .await
        .expect("session starts");
    session.run(UserInput::text("hi")).await.unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "one provider request for one turn");
    let first_system = requests[0].messages.first().expect("a system message");
    assert!(
        first_system
            .joined_text()
            .contains("terminal coding assistant"),
        "system prompt from the context crate's prompt builder reached the provider"
    );

    assert!(
        observer.0.load(Ordering::Relaxed),
        "missing completion event"
    );
}
