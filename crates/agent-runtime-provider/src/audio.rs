//! Defensive wire projection, including callers that bypass context planning.

use agent_runtime_core::content::{Role, audio};
use agent_runtime_core::provider::ProviderRequest;

pub(super) fn project(request: &mut ProviderRequest, accepts_audio: bool) {
    for message in &mut request.messages {
        if !accepts_audio || !matches!(message.role, Role::User | Role::Tool) {
            audio::project(&mut message.content, &mut |_, _| false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::{AnthropicConfig, AnthropicProvider};
    use crate::gemini::{GeminiInteractionsConfig, GeminiInteractionsProvider};
    use crate::openai::{OpenAiConfig, OpenAiProvider};
    use crate::responses::{ResponsesConfig, ResponsesProvider};
    use crate::transport::{ByteStream, HttpRequest, HttpTransport};
    use agent_runtime_core::cancel::Cancellation;
    use agent_runtime_core::clock::Deadline;
    use agent_runtime_core::content::{ContentPart, Message, ToolCall, ToolResultBlock};
    use agent_runtime_core::provider::{
        ModelId, Provider, ProviderAttemptPurpose, ProviderCallContext, ProviderError,
    };
    use agent_runtime_core::store::Secret;
    use async_trait::async_trait;
    use futures_util::StreamExt;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default, Clone)]
    struct Capture(Arc<Mutex<Value>>);

    #[async_trait]
    impl HttpTransport for Capture {
        async fn post_stream(&self, request: HttpRequest) -> Result<ByteStream, ProviderError> {
            *self.0.lock().unwrap() = serde_json::from_slice(&request.body).unwrap();
            Ok(Box::pin(futures_util::stream::empty()))
        }
    }

    #[tokio::test]
    async fn audio_user_and_tool_parts_are_sent_only_on_responses() {
        let capture = Capture::default();
        let key = Secret::new("test");
        let model = "astra";
        let providers: Vec<Box<dyn Provider>> = vec![
            Box::new(
                ResponsesProvider::new(
                    capture.clone(),
                    ResponsesConfig::openai(model).with_api_key(key.clone()),
                )
                .unwrap(),
            ),
            Box::new(OpenAiProvider::new(
                capture.clone(),
                OpenAiConfig::openai(model).with_api_key(key.clone()),
            )),
            Box::new(AnthropicProvider::new(
                capture.clone(),
                AnthropicConfig::anthropic(model).with_api_key(key.clone()),
            )),
            Box::new(
                GeminiInteractionsProvider::new(
                    capture.clone(),
                    GeminiInteractionsConfig::google(model).with_api_key(key),
                )
                .unwrap(),
            ),
        ];
        let clip = |url: &str, transcript: &str| ContentPart::Audio {
            url: url.into(),
            duration_seconds: 7,
            transcript: Some(transcript.into()),
        };
        let user = "data:audio/wav;base64,QUJD";
        let tool = "https://example.org/private.wav";
        let request = ProviderRequest::new(
            ModelId::new(model),
            vec![
                Message {
                    role: Role::User,
                    content: vec![clip(user, "question")],
                },
                Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                    id: "call".into(),
                    name: "listen".into(),
                    arguments: json!({}),
                })]),
                Message::tool_result(ToolResultBlock {
                    call_id: "call".into(),
                    name: "listen".into(),
                    content: vec![
                        ContentPart::text("before"),
                        clip(tool, "answer"),
                        ContentPart::text("after"),
                    ],
                    is_error: false,
                }),
            ],
        );
        for (index, provider) in providers.iter().enumerate() {
            let ctx = ProviderCallContext {
                session: "session".into(),
                request_id: "request".into(),
                attempt_id: "attempt".into(),
                cache_identity: None,
                purpose: ProviderAttemptPurpose::Ordinary,
                cancel: Cancellation::new(),
                deadline: Deadline::never(),
            };
            let mut stream = provider.stream(request.clone(), ctx).await.unwrap();
            while stream.next().await.is_some() {}
            let body = capture.0.lock().unwrap().take();
            let wire = body.to_string();
            if index == 0 {
                assert_eq!(
                    body["input"][0]["content"],
                    json!([{"type":"input_audio", "audio_url":user}])
                );
                assert_eq!(
                    body["input"][2],
                    json!({"type":"function_call_output", "call_id":"call", "output":[
                        {"type":"input_text", "text":"before"}, {"type":"input_audio", "audio_url":tool}, {"type":"input_text", "text":"after"}
                    ]})
                );
                assert!(!wire.contains("question") && !wire.contains("answer"));
            } else {
                assert!(
                    wire.contains("question") && wire.contains("answer") && wire.contains("7s"),
                    "{wire}"
                );
                assert!(!wire.contains(user) && !wire.contains(tool));
            }
        }
    }
}
