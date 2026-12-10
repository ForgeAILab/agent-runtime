use std::{collections::VecDeque, sync::Mutex};

use futures_util::stream;
use serde_json::json;

use super::*;
use crate::error_redaction::PROVIDER_DETAIL_KEY;

const BASE: &str = "https://provider.example";
const KEY: &str = "k-1";

#[derive(Debug)]
struct FakeTransport {
    requests: Mutex<Vec<HttpRequest>>,
    responses: Mutex<VecDeque<Result<HttpResponse, ProviderError>>>,
}

impl FakeTransport {
    fn new(responses: impl IntoIterator<Item = Result<HttpResponse, ProviderError>>) -> Self {
        Self {
            requests: Mutex::default(),
            responses: Mutex::new(responses.into_iter().collect()),
        }
    }
}

#[async_trait]
impl ModelDiscoveryTransport for FakeTransport {
    async fn get(&self, request: HttpRequest) -> Result<HttpResponse, ProviderError> {
        self.requests.lock().unwrap().push(request);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected GET")
    }
}

fn page(body: &str) -> Result<HttpResponse, ProviderError> {
    Ok(HttpResponse::body_only(Box::pin(stream::iter([Ok(body
        .as_bytes()
        .to_vec())]))))
}

fn header<'a>(request: &'a HttpRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

#[tokio::test]
async fn openai_protocols_list_at_the_configured_base() {
    for protocol in [
        VendorProtocol::OpenAiChatCompletions,
        VendorProtocol::OpenAiResponses,
    ] {
        let transport =
            FakeTransport::new([page(r#"{"data":[{"id":"model","display_name":"Model"}]}"#)]);
        let models = discover_models(
            &transport,
            protocol,
            &format!("{BASE}/proxy/v1/"),
            Some(&Secret::new(KEY)),
        )
        .await
        .unwrap();
        assert_eq!(
            models,
            [DiscoveredModel {
                id: ModelId::new("model"),
                display_name: Some("Model".into()),
                context_tokens: None,
                max_input_tokens: None,
                max_output_tokens: None,
            }]
        );
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, format!("{BASE}/proxy/v1/models"));
        assert_eq!(header(&requests[0], "authorization"), Some("Bearer k-1"));
        assert!(requests[0].body.is_empty());
    }
}

#[tokio::test]
async fn local_discovery_accepts_an_empty_list_without_auth() {
    let transport = FakeTransport::new([page(r#"{"data":[]}"#)]);
    let models = discover_models(
        &transport,
        VendorProtocol::OpenAiChatCompletions,
        "http://localhost:11434/v1",
        None,
    )
    .await
    .unwrap();
    assert!(models.is_empty());
    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests[0].url, "http://localhost:11434/v1/models");
    assert_eq!(header(&requests[0], "authorization"), None);
}

#[tokio::test]
async fn anthropic_follows_last_id_with_version_and_key() {
    let cursor = "https://other.example/?inject=1&v=a+b";
    let first = json!({
        "data": [{"id":"claude-1","display_name":"Claude One"}],
        "has_more": true, "last_id": cursor
    });
    let transport = FakeTransport::new([
        page(&first.to_string()),
        page(r#"{"data":[{"id":"claude-2"}],"has_more":false,"last_id":"claude-2"}"#),
    ]);

    let models = discover_models(
        &transport,
        VendorProtocol::AnthropicMessages,
        BASE,
        Some(&Secret::new(KEY)),
    )
    .await
    .unwrap();
    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["claude-1", "claude-2"]
    );
    assert_eq!(models[0].display_name.as_deref(), Some("Claude One"));
    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests[0].url, format!("{BASE}/v1/models"));
    let next = Url::parse(&requests[1].url).unwrap();
    assert_eq!(next.origin(), Url::parse(BASE).unwrap().origin());
    assert_eq!(next.path(), "/v1/models");
    assert_eq!(
        next.query_pairs().collect::<Vec<_>>(),
        [("after_id".into(), cursor.into())]
    );
    for request in requests.iter() {
        assert_eq!(header(request, "x-api-key"), Some(KEY));
        assert_eq!(header(request, "anthropic-version"), Some("2023-06-01"));
    }
}

#[tokio::test]
async fn gemini_paginates_and_carries_generation_limits() {
    let transport = FakeTransport::new([
        page(
            r#"{"models":[
            {"name":"models/gemini-chat","displayName":"Gemini Chat","inputTokenLimit":100000,"outputTokenLimit":8000,"supportedGenerationMethods":["countTokens","generateContent"]},
            {"name":"models/embed","supportedGenerationMethods":["embedContent"]}
        ],"nextPageToken":"a+b&x=y"}"#,
        ),
        page(
            r#"{"models":[
            {"name":"models/gemini-other","inputTokenLimit":0,"outputTokenLimit":100000001,"supportedGenerationMethods":["generateContent"]}
        ]}"#,
        ),
    ]);

    let models = discover_models(
        &transport,
        VendorProtocol::GeminiInteractions,
        &format!("{BASE}/v1beta/"),
        Some(&Secret::new(KEY)),
    )
    .await
    .unwrap();
    assert_eq!(
        models,
        [
            DiscoveredModel {
                id: ModelId::new("gemini-chat"),
                display_name: Some("Gemini Chat".into()),
                context_tokens: None,
                max_input_tokens: Some(100_000),
                max_output_tokens: Some(8000),
            },
            DiscoveredModel {
                id: ModelId::new("gemini-other"),
                display_name: None,
                context_tokens: None,
                max_input_tokens: None,
                max_output_tokens: None,
            },
        ]
    );
    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests[0].url, format!("{BASE}/v1beta/models"));
    let next = Url::parse(&requests[1].url).unwrap();
    assert_eq!(next.path(), "/v1beta/models");
    assert_eq!(
        next.query_pairs().collect::<Vec<_>>(),
        [("pageToken".into(), "a+b&x=y".into())]
    );
    for request in requests.iter() {
        assert_eq!(header(request, "x-goog-api-key"), Some(KEY));
        assert_eq!(header(request, "authorization"), None);
    }
}

#[tokio::test]
async fn page_ten_must_complete_the_list() {
    for last_has_more in [false, true] {
        let transport = FakeTransport::new((0..MAX_PAGES).map(|page_number| {
            page(
                &json!({
                    "data": [{"id": format!("model-{page_number}")}],
                    "has_more": last_has_more || page_number + 1 != MAX_PAGES,
                    "last_id": format!("model-{page_number}"),
                })
                .to_string(),
            )
        }));
        let result = discover_models(
            &transport,
            VendorProtocol::AnthropicMessages,
            &format!("{BASE}/v1"),
            None,
        )
        .await;
        assert_eq!(transport.requests.lock().unwrap().len(), MAX_PAGES);
        if last_has_more {
            let error = result.unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::MalformedStream);
            assert!(error.message.contains("ten pages"));
        } else {
            assert_eq!(result.unwrap().len(), MAX_PAGES);
        }
    }
}

#[tokio::test]
async fn missing_and_repeated_cursors_fail() {
    let missing = FakeTransport::new([page(r#"{"data":[],"has_more":true}"#)]);
    let repeated = r#"{"data":[],"has_more":true,"last_id":"same"}"#;
    let repeated = FakeTransport::new([page(repeated), page(repeated)]);
    for (transport, requests) in [(missing, 1), (repeated, 2)] {
        let error = discover_models(&transport, VendorProtocol::AnthropicMessages, BASE, None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::MalformedStream);
        assert_eq!(transport.requests.lock().unwrap().len(), requests);
    }
}

#[tokio::test]
async fn response_size_limit_counts_bytes_across_chunks() {
    for extra in [0, 1] {
        let prefix = b"{\"data\":[]}".to_vec();
        let payload = vec![b' '; MAX_RESPONSE_BYTES - prefix.len() + extra];
        let transport =
            FakeTransport::new([Ok(HttpResponse::body_only(Box::pin(stream::iter([
                Ok(prefix),
                Ok(payload),
            ]))))]);
        let result = discover_models(
            &transport,
            VendorProtocol::OpenAiChatCompletions,
            BASE,
            None,
        )
        .await;
        if extra == 0 {
            assert!(result.unwrap().is_empty());
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::MalformedStream);
            assert!(error.message.contains("4 MiB"));
        }
    }
}

#[tokio::test]
async fn request_timeout_covers_a_stalled_body() {
    let transport = FakeTransport::new([Ok(HttpResponse::body_only(Box::pin(stream::pending())))]);
    let request = HttpRequest {
        url: format!("{BASE}/models"),
        headers: Vec::new(),
        body: Vec::new(),
    };
    let error = fetch_page(&transport, request, None, Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Timeout);
}

#[tokio::test]
async fn unauthorized_statuses_are_credential_safe() {
    for status in [401, 403] {
        let transport = FakeTransport::new([Ok(HttpResponse {
            status,
            headers: vec![("authorization".into(), format!("Bearer {KEY}"))],
            body: Box::pin(stream::iter([Ok(
                format!("authorization: Bearer {KEY}").into_bytes()
            )])),
        })]);
        let error = discover_models(
            &transport,
            VendorProtocol::OpenAiChatCompletions,
            BASE,
            Some(&Secret::new(KEY)),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Auth);
        assert_eq!(
            error.metadata.get(HTTP_STATUS_KEY),
            Some(&MetaValue::Int(status.into()))
        );
        assert!(!format!("{error:?} {error}").contains(KEY));
    }
}

#[tokio::test]
async fn transport_and_stream_errors_are_sanitized_even_for_short_keys() {
    fn reflected_error() -> ProviderError {
        let mut error = ProviderError::new(
            ProviderErrorKind::Network,
            format!("Authorization: Bearer {KEY}"),
        );
        error
            .metadata
            .insert(PROVIDER_DETAIL_KEY, format!("bad key: {KEY}"));
        error
            .metadata
            .insert("raw".to_owned(), format!("Bearer {KEY}"));
        error.metadata.insert(HTTP_STATUS_KEY, 403_u64);
        error
    }

    let responses = [
        Err(reflected_error()),
        Ok(HttpResponse::body_only(Box::pin(stream::iter([Err(
            reflected_error(),
        )])))),
        page(&format!("invalid response includes {KEY}")),
    ];
    for (response, kind) in responses.into_iter().zip([
        ProviderErrorKind::Auth,
        ProviderErrorKind::Auth,
        ProviderErrorKind::MalformedStream,
    ]) {
        let transport = FakeTransport::new([response]);
        let error = discover_models(
            &transport,
            VendorProtocol::OpenAiResponses,
            BASE,
            Some(&Secret::new(KEY)),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, kind);
        assert!(!format!("{error:?} {error}").contains(KEY));
        assert!(!serde_json::to_string(&error).unwrap().contains(KEY));
    }
}

#[tokio::test]
async fn invalid_base_urls_fail_before_sending_the_key() {
    let transport = FakeTransport::new([]);
    for base in [
        "file:///etc/models",
        "https://user:opaque@provider.example",
        "https://provider.example/v1?key=opaque",
        "https://provider.example/v1#opaque",
        "https://provider.example/v1/{account_id}",
    ] {
        let error = discover_models(
            &transport,
            VendorProtocol::OpenAiChatCompletions,
            base,
            Some(&Secret::new(KEY)),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert!(!format!("{error:?}").contains("opaque"));
    }
    assert!(transport.requests.lock().unwrap().is_empty());
}

#[cfg(feature = "reqwest-transport")]
#[tokio::test]
async fn reqwest_discovery_requires_an_origin_pin_before_dns() {
    use crate::{DestinationPolicy, ReqwestTransport};
    let base = "https://never-resolve.invalid/v1";
    for transport in [
        ReqwestTransport::new(DestinationPolicy::PublicHttps)
            .with_origin(base)
            .unwrap(),
        ReqwestTransport::new(DestinationPolicy::ConfiguredOrigin),
        ReqwestTransport::new(DestinationPolicy::ConfiguredOrigin)
            .with_origin("https://other.invalid")
            .unwrap(),
    ] {
        let error = discover_models(
            &transport,
            VendorProtocol::OpenAiChatCompletions,
            base,
            None,
        )
        .await
        .unwrap_err();
        assert!(!error.message.contains("DNS"));
        assert!(matches!(
            error.kind,
            ProviderErrorKind::BadRequest | ProviderErrorKind::Network
        ));
    }
}

#[tokio::test]
async fn openai_compatible_discovery_reads_gateway_limits_and_ignores_malformed_caps() {
    let payload = json!({
        "data": [
            {
                "id": "selected-large",
                "display_name": "Selected Large",
                "context_window": 1_048_576,
                "max_output_tokens": 256_000,
                "limits": { "context": 1_048_576, "input": 1_048_576, "output": 256_000 }
            },
            {
                "id": "claude-premium",
                "name": "Claude Premium",
                "max_model_len": 1_000_000
            },
            {
                "id": "openrouter-model",
                "context_length": 200_000,
                "top_provider": { "context_length": 1_000_000, "max_completion_tokens": 64_000 }
            },
            {
                "id": "broken-limits",
                "context_length": 0,
                "max_output_tokens": -5,
                "max_tokens": "8000",
                "max_input_tokens": 100_000_001
            }
        ]
    });
    let transport = FakeTransport::new([page(&payload.to_string())]);
    let models = discover_models(
        &transport,
        VendorProtocol::OpenAiChatCompletions,
        BASE,
        Some(&Secret::new(KEY)),
    )
    .await
    .unwrap();
    assert_eq!(
        models,
        [
            DiscoveredModel {
                id: ModelId::new("selected-large"),
                display_name: Some("Selected Large".into()),
                context_tokens: Some(1_048_576),
                max_input_tokens: Some(1_048_576),
                max_output_tokens: Some(256_000),
            },
            DiscoveredModel {
                id: ModelId::new("claude-premium"),
                display_name: Some("Claude Premium".into()),
                context_tokens: Some(1_000_000),
                max_input_tokens: None,
                max_output_tokens: None,
            },
            DiscoveredModel {
                id: ModelId::new("openrouter-model"),
                display_name: None,
                context_tokens: Some(200_000),
                max_input_tokens: None,
                max_output_tokens: Some(64_000),
            },
            DiscoveredModel {
                id: ModelId::new("broken-limits"),
                display_name: None,
                context_tokens: None,
                max_input_tokens: None,
                max_output_tokens: None,
            },
        ]
    );
}
