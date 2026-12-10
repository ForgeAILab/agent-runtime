//! Provider model listing for configuration flows.

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use agent_runtime_core::metadata::MetaValue;
use agent_runtime_core::provider::{ModelId, ProviderError, ProviderErrorKind};
use agent_runtime_core::store::Secret;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::anthropic::ANTHROPIC_VERSION;
use crate::catalog::models_dev::MAX_ACCEPTED_CONTEXT_TOKENS;
use crate::error_redaction::{self, HTTP_STATUS_KEY, RequestCredentials};
use crate::transport::{HttpRequest, HttpResponse};
use crate::vendors::VendorProtocol;

const MAX_PAGES: usize = 10;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A GET transport bound to the configured origin (scheme, host, and port).
///
/// Implementations must reject other origins, disable redirects, and cancel
/// I/O when the request future or response stream is dropped. With the
/// `reqwest-transport` feature, use
/// `ReqwestTransport::new(DestinationPolicy::ConfiguredOrigin).with_origin(base_url)`.
#[async_trait]
pub trait ModelDiscoveryTransport: Send + Sync + fmt::Debug {
    /// Sends a GET and streams the response. HTTP failures may be returned as
    /// a response status or as a classified error with `http.status` metadata.
    async fn get(&self, request: HttpRequest) -> Result<HttpResponse, ProviderError>;
}

/// One model advertised by a provider. Context, input, and output caps are independent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: ModelId,
    pub display_name: Option<String>,
    pub context_tokens: Option<u32>,
    pub max_input_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
}

/// Lists models through a transport bound to `base_url`'s origin.
///
/// Pass the adapter's base URL, including any proxy prefix. For Anthropic and
/// Gemini, the protocol's API version is appended when absent. An absent key
/// sends no credential header. HTTP 401 and 403 return [`ProviderErrorKind::Auth`].
/// Each page has a ten-second deadline including body reads, and a 4 MiB body
/// cap. Discovery returns an error if ten pages cannot complete the list.
pub async fn discover_models(
    transport: &dyn ModelDiscoveryTransport,
    protocol: VendorProtocol,
    base_url: &str,
    api_key: Option<&Secret>,
) -> Result<Vec<DiscoveredModel>, ProviderError> {
    let endpoint = models_endpoint(protocol, base_url)?;
    let mut headers = vec![("accept".into(), "application/json".into())];
    if protocol == VendorProtocol::AnthropicMessages {
        headers.push(("anthropic-version".into(), ANTHROPIC_VERSION.into()));
    }
    if let Some(api_key) = api_key {
        let key = api_key.expose();
        headers.push(match protocol {
            VendorProtocol::OpenAiChatCompletions | VendorProtocol::OpenAiResponses => {
                ("authorization".into(), format!("Bearer {key}"))
            }
            VendorProtocol::AnthropicMessages => ("x-api-key".into(), key.into()),
            VendorProtocol::GeminiInteractions => ("x-goog-api-key".into(), key.into()),
        });
    }

    let mut models = Vec::new();
    let mut cursor: Option<(&str, String)> = None;
    let mut seen_cursors = HashSet::new();
    for _ in 0..MAX_PAGES {
        let mut url = endpoint.clone();
        if let Some((parameter, value)) = cursor.as_ref() {
            url.query_pairs_mut().append_pair(parameter, value);
        }
        let request = HttpRequest {
            url: url.into(),
            headers: headers.clone(),
            body: Vec::new(),
        };
        let body = fetch_page(transport, request, api_key, REQUEST_TIMEOUT).await?;
        cursor = read_page(protocol, &body, &mut models)?;
        let Some((_, value)) = &cursor else {
            return Ok(models);
        };
        if !seen_cursors.insert(value.clone()) {
            return Err(malformed("provider repeated a model listing cursor"));
        }
    }
    Err(malformed("provider model listing exceeded ten pages"))
}

fn models_endpoint(protocol: VendorProtocol, base_url: &str) -> Result<Url, ProviderError> {
    let invalid_url = || {
        ProviderError::new(
            ProviderErrorKind::BadRequest,
            "invalid model discovery base URL",
        )
    };
    let mut url = Url::parse(base_url).map_err(|_| invalid_url())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || base_url.contains(['{', '}'])
    {
        return Err(invalid_url());
    }
    let version = match protocol {
        VendorProtocol::AnthropicMessages => Some("v1"),
        VendorProtocol::GeminiInteractions => Some("v1beta"),
        VendorProtocol::OpenAiChatCompletions | VendorProtocol::OpenAiResponses => None,
    };
    let base_path = url.path().trim_end_matches('/');
    let path = match version {
        Some(version) if base_path.rsplit('/').next() != Some(version) => {
            format!("{base_path}/{version}/models")
        }
        _ => format!("{base_path}/models"),
    };
    url.set_path(&path);
    Ok(url)
}

async fn fetch_page(
    transport: &dyn ModelDiscoveryTransport,
    request: HttpRequest,
    api_key: Option<&Secret>,
    timeout: Duration,
) -> Result<Vec<u8>, ProviderError> {
    let mut credentials = RequestCredentials::from_request(&request);
    if let Some(api_key) = api_key {
        credentials = credentials.with_secret(api_key);
    }
    let sanitize = |mut error: ProviderError| {
        if matches!(
            error.metadata.get(HTTP_STATUS_KEY),
            Some(MetaValue::Int(401 | 403))
        ) {
            error.kind = ProviderErrorKind::Auth;
        }
        error_redaction::sanitize(error, &credentials)
    };

    tokio::time::timeout(timeout, async {
        let response = transport.get(request).await.map_err(&sanitize)?;
        let kind = match response.status {
            200..=299 => None,
            401 | 403 => Some(ProviderErrorKind::Auth),
            429 => Some(ProviderErrorKind::RateLimited),
            400..=499 => Some(ProviderErrorKind::BadRequest),
            500..=599 => Some(ProviderErrorKind::Server),
            _ => Some(ProviderErrorKind::Network),
        };
        if let Some(kind) = kind {
            let mut error = ProviderError::new(kind, "");
            error
                .metadata
                .insert(HTTP_STATUS_KEY, u64::from(response.status));
            return Err(sanitize(error));
        }

        let mut body = Vec::new();
        let mut chunks = response.body;
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(&sanitize)?;
            if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                return Err(malformed("provider model listing response exceeded 4 MiB"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    })
    .await
    .map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::Timeout,
            "provider model listing timed out",
        )
    })?
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<Value>,
    #[serde(default)]
    has_more: bool,
    last_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelList {
    models: Vec<GeminiModel>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModel {
    name: String,
    display_name: Option<String>,
    input_token_limit: Option<u64>,
    output_token_limit: Option<u64>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
}

fn read_page(
    protocol: VendorProtocol,
    body: &[u8],
    models: &mut Vec<DiscoveredModel>,
) -> Result<Option<(&'static str, String)>, ProviderError> {
    let invalid_json = |_| malformed("provider model listing response was malformed");
    match protocol {
        VendorProtocol::GeminiInteractions => {
            let page: GeminiModelList = serde_json::from_slice(body).map_err(invalid_json)?;
            for model in page.models {
                if !model
                    .supported_generation_methods
                    .iter()
                    .any(|method| method == "generateContent")
                {
                    continue;
                }
                let id = model.name.strip_prefix("models/").unwrap_or(&model.name);
                models.push(DiscoveredModel {
                    id: checked_model_id(id.to_owned())?,
                    display_name: model.display_name.filter(|name| !name.trim().is_empty()),
                    context_tokens: None,
                    max_input_tokens: reported_limit(model.input_token_limit),
                    max_output_tokens: reported_limit(model.output_token_limit),
                });
            }
            Ok(page
                .next_page_token
                .filter(|token| !token.is_empty())
                .map(|token| ("pageToken", token)))
        }
        _ => {
            let page: ModelList = serde_json::from_slice(body).map_err(invalid_json)?;
            for entry in &page.data {
                models.push(parse_listed_model(entry)?);
            }
            if protocol == VendorProtocol::AnthropicMessages && page.has_more {
                let cursor = page
                    .last_id
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| {
                        malformed("provider model listing did not include a continuation cursor")
                    })?;
                return Ok(Some(("after_id", cursor)));
            }
            Ok(None)
        }
    }
}

fn parse_listed_model(entry: &Value) -> Result<DiscoveredModel, ProviderError> {
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("provider model listing response was malformed"))?;
    let display_name = ["display_name", "name"].iter().find_map(|field| {
        entry
            .get(*field)
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
    });
    let nested = entry.get("top_provider");
    let limits = entry.get("limits");
    let read = |source: &Value, fields: &[&str]| {
        fields
            .iter()
            .find_map(|field| reported_limit(source.get(*field).and_then(Value::as_u64)))
    };
    const CONTEXT_FIELDS: &[&str] = &[
        "context_length",
        "context_window",
        "max_model_len",
        "max_context_tokens",
        "max_context_window",
    ];
    const INPUT_FIELDS: &[&str] = &["max_input_tokens", "max_prompt_tokens"];
    const OUTPUT_FIELDS: &[&str] = &["max_output_tokens", "max_completion_tokens", "max_tokens"];
    Ok(DiscoveredModel {
        id: checked_model_id(id.to_owned())?,
        display_name,
        context_tokens: read(entry, CONTEXT_FIELDS)
            .or_else(|| nested.and_then(|source| read(source, CONTEXT_FIELDS)))
            .or_else(|| limits.and_then(|source| read(source, &["context"]))),
        max_input_tokens: read(entry, INPUT_FIELDS)
            .or_else(|| nested.and_then(|source| read(source, INPUT_FIELDS)))
            .or_else(|| limits.and_then(|source| read(source, &["input"]))),
        max_output_tokens: read(entry, OUTPUT_FIELDS)
            .or_else(|| nested.and_then(|source| read(source, OUTPUT_FIELDS)))
            .or_else(|| limits.and_then(|source| read(source, &["output"]))),
    })
}

fn checked_model_id(id: String) -> Result<ModelId, ProviderError> {
    if id.trim().is_empty() {
        return Err(malformed(
            "provider model listing included an empty model ID",
        ));
    }
    Ok(ModelId::new(id))
}

fn reported_limit(limit: Option<u64>) -> Option<u32> {
    let limit = u32::try_from(limit?).ok()?;
    (1..=MAX_ACCEPTED_CONTEXT_TOKENS)
        .contains(&limit)
        .then_some(limit)
}

fn malformed(message: &str) -> ProviderError {
    ProviderError::new(ProviderErrorKind::MalformedStream, message)
}

#[cfg(test)]
mod tests;
