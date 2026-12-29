//! Native OpenAI Responses protocol adapter.
//!
//! The first fixture-verified deployment of this protocol adapter is xAI's
//! Responses endpoint.  The adapter deliberately keeps the protocol name in
//! its public API: hosts choose the base URL and model profile, while this
//! module owns stateless input-item encoding and typed SSE normalization.
//!
//! Requests always resend canonical local history with `stream=true` and
//! `store=false`.  Responses reasoning items are represented by the existing
//! signed [`ContentPart::Reasoning`] contract: visible summary text is the
//! canonical text and `encrypted_content` is the opaque signature used on
//! continuation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_stream::stream;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};

use agent_runtime_core::cancel::Cancellation;
use agent_runtime_core::clock::{Clock, Deadline, SystemClock};
use agent_runtime_core::content::{ContentPart, Message, Role};
use agent_runtime_core::ids::SessionId;
use agent_runtime_core::provider::{
    AuthKind, Capabilities, FinishReason, HostedSearchAction, ModelDescriptor, ModelId,
    PromptCacheControl, Provider, ProviderCacheBehavior, ProviderCacheContract,
    ProviderCallContext, ProviderError, ProviderErrorKind, ProviderRequest, ProviderStream,
    ProviderStreamEvent, ReasoningSupport, ToolChoice, TrailingSystemPlacement,
};
use agent_runtime_core::provider_credential::{
    CredentialInvalidation, ProviderAuthRejection, ProviderCredentialError,
    ProviderCredentialLease, ProviderCredentialRecovery, ProviderCredentialRevision,
    ProviderCredentialSource, ProviderCredentialTarget, StaticProviderCredentialSource,
};
use agent_runtime_core::store::Secret;
use agent_runtime_core::usage::{CounterKind, UsageDelta};

use super::error_redaction::{self, RequestCredentials};
use super::ratelimit;
use super::transport::{HttpRequest, HttpTransport};

/// The path appended to a configured Responses API base URL.
pub const RESPONSES_PATH: &str = "responses";
/// Default validity requested from renewable credentials before provider I/O.
pub const DEFAULT_CREDENTIAL_MINIMUM_VALIDITY_MS: u64 = 30_000;

const OFFICIAL_OPENAI_RESPONSES_BASE_URL: &str = crate::vendors::OPENAI.base_url;

const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_MESSAGES: usize = 2_048;
const MAX_CONTENT_PARTS: usize = 8_192;
const MAX_TEXT_CHARS: usize = 2 * 1024 * 1024;
const MAX_SIGNATURE_CHARS: usize = 128 * 1024;
const MAX_TOOL_NAME_CHARS: usize = 256;
const MAX_REASONING_EFFORT_CHARS: usize = 64;
const MAX_TOOL_CALLS: usize = 512;
const MAX_ARGUMENT_BYTES: usize = 2 * 1024 * 1024;
const MAX_STREAM_EVENTS: usize = 200_000;
const MAX_SSE_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Configuration for [`ResponsesProvider`].
pub struct ResponsesConfig {
    /// An absolute API base URL, for example `https://api.x.ai/v1`.
    pub base_url: String,
    /// The single model served by this configured adapter.
    pub model: ModelId,
    /// Host-resolved model capabilities and limits.
    pub capabilities: Capabilities,
    /// Static API-key compatibility path. Renewable credentials should use
    /// [`ResponsesProvider::with_credential_source`].
    pub api_key: Option<Secret>,
    /// Additional headers sent with every request.
    pub extra_headers: Vec<(String, String)>,
    /// How the terminal `response.completed`/`response.incomplete` payload's
    /// `output` array is treated.
    pub terminal_output: TerminalOutputPolicy,
}

/// How a Responses stream's terminal payload contributes to the turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TerminalOutputPolicy {
    /// Reconcile the terminal `output` array with the streamed items,
    /// treating divergence as a malformed stream. The platform Responses API
    /// keeps both views consistent.
    #[default]
    Reconcile,
    /// Trust the streamed `output_item.done` items and read only usage from
    /// the terminal payload. The ChatGPT/Codex backend re-serializes items in
    /// the terminal payload (e.g. freshly re-encrypted reasoning), so
    /// reconciliation would reject valid streams; reference clients ignore
    /// the terminal output entirely.
    UsageOnly,
}

impl fmt::Debug for ResponsesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names = self
            .extra_headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        f.debug_struct("ResponsesConfig")
            .field(
                "base_url",
                &super::error_redaction::url_for_debug(&self.base_url),
            )
            .field("model", &self.model)
            .field("capabilities", &self.capabilities)
            .field("api_key_configured", &self.api_key.is_some())
            .field("extra_header_names", &header_names)
            .finish()
    }
}

impl ResponsesConfig {
    /// Builds a Grok-compatible Responses configuration.
    ///
    /// Context-window and output-limit values remain host/catalog policy, so
    /// the default leaves `max_output_tokens` unknown.  Hosts may replace the
    /// public capability value with the profile resolved for a particular
    /// model.
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: ModelId::new(model),
            capabilities: Capabilities {
                hosted_web_search: true,
                streaming: true,
                tools: true,
                reasoning: ReasoningSupport::Controllable,
                structured_output: true,
                usage: true,
                cache: true,
                prompt_cache: PromptCacheControl::Implicit,
                cache_contract: None,
                auth: AuthKind::ApiKey,
                continuation: false,
                max_output_tokens: None,
            },
            api_key: None,
            extra_headers: Vec::new(),
            terminal_output: TerminalOutputPolicy::Reconcile,
        }
    }

    /// Sets the static API key for authentication.
    pub fn with_api_key(mut self, api_key: Secret) -> Self {
        self.api_key = Some(api_key);
        self
    }

    /// Adds an extra HTTP header sent with every request.
    pub fn with_extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    /// Sets the capabilities for the model.
    pub fn with_capabilities(mut self, capabilities: Capabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Overrides the legacy prompt-cache declaration.
    ///
    /// This generic Responses adapter currently emits only OpenAI's implicit
    /// routing key. Explicit breakpoint/resource declarations are normalized
    /// to `ImplicitPrefix` when the provider is constructed until a
    /// model-gated wire implementation is added.
    pub fn with_prompt_cache(mut self, cache: PromptCacheControl) -> Self {
        self.capabilities.override_prompt_cache(cache);
        self
    }

    /// Preset config for xAI Grok Responses (`https://api.x.ai/v1`).
    pub fn xai(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::XAI.base_url, model)
    }

    /// Preset config for the OpenAI platform Responses API
    /// (`https://api.openai.com/v1`).
    pub fn openai(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::OPENAI.base_url, model)
    }

    /// Preset config for the ChatGPT/Codex Responses backend
    /// ([`CHATGPT_CODEX_BASE_URL`]) used by ChatGPT OAuth accounts.
    ///
    /// The backend authenticates the OAuth bearer token against the Codex
    /// CLI OAuth client and rejects requests that do not carry that client's
    /// identifying headers. It also re-serializes terminal output (reasoning
    /// items get freshly re-encrypted), so the terminal payload is consumed
    /// for usage only. Pair with [`Self::with_chatgpt_account`] when the
    /// token spans multiple workspace accounts.
    pub fn chatgpt(model: impl Into<String>) -> Self {
        let mut config = Self::new(CHATGPT_CODEX_BASE_URL, model)
            .with_extra_header("OpenAI-Beta", "responses=experimental")
            .with_extra_header("originator", "codex_cli_rs");
        config.capabilities.auth = AuthKind::Bearer;
        config.terminal_output = TerminalOutputPolicy::UsageOnly;
        config
    }

    /// Adds the `chatgpt-account-id` header selecting which of the OAuth
    /// token's workspace accounts the request bills against.
    pub fn with_chatgpt_account(self, account_id: impl Into<String>) -> Self {
        self.with_extra_header("chatgpt-account-id", account_id)
    }
}

/// The ChatGPT/Codex Responses endpoint served to ChatGPT OAuth accounts.
pub const CHATGPT_CODEX_BASE_URL: &str = crate::vendors::CHATGPT.base_url;

/// A native, stateless OpenAI Responses provider over injected HTTP.
pub struct ResponsesProvider<T: HttpTransport> {
    transport: T,
    config: ResponsesConfig,
    responses_url: String,
    credential_source: Option<Arc<dyn ProviderCredentialSource>>,
    credential_target: ProviderCredentialTarget,
    credential_minimum_validity_ms: u64,
    clock: Arc<dyn Clock>,
}

impl<T: HttpTransport> fmt::Debug for ResponsesProvider<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponsesProvider")
            .field("config", &self.config)
            .field("credential_configured", &self.credential_source.is_some())
            .field(
                "credential_minimum_validity_ms",
                &self.credential_minimum_validity_ms,
            )
            .finish_non_exhaustive()
    }
}

impl<T: HttpTransport> ResponsesProvider<T> {
    /// Builds an adapter using the optional static key in `config`.
    pub fn new(transport: T, mut config: ResponsesConfig) -> Result<Self, ProviderError> {
        normalize_cache_capabilities(&mut config.capabilities, &config.base_url);
        let credential_source = config.api_key.take().map(|secret| {
            Arc::new(StaticProviderCredentialSource::new(secret))
                as Arc<dyn ProviderCredentialSource>
        });
        Self::from_source(
            transport,
            config,
            default_credential_target(),
            credential_source,
        )
    }

    /// Builds an adapter using a host-owned renewable credential source.
    pub fn with_credential_source(
        transport: T,
        mut config: ResponsesConfig,
        credential_target: ProviderCredentialTarget,
        credential_source: Arc<dyn ProviderCredentialSource>,
    ) -> Result<Self, ProviderError> {
        normalize_cache_capabilities(&mut config.capabilities, &config.base_url);
        if config.api_key.is_some() {
            return Err(bad_request(
                "conflicting Responses provider credential configuration",
            ));
        }
        Self::from_source(
            transport,
            config,
            credential_target,
            Some(credential_source),
        )
    }

    fn from_source(
        transport: T,
        config: ResponsesConfig,
        credential_target: ProviderCredentialTarget,
        credential_source: Option<Arc<dyn ProviderCredentialSource>>,
    ) -> Result<Self, ProviderError> {
        let responses_url = validated_responses_url(&config.base_url)?;
        validate_config(&config)?;
        Ok(Self {
            transport,
            config,
            responses_url,
            credential_source,
            credential_target,
            credential_minimum_validity_ms: DEFAULT_CREDENTIAL_MINIMUM_VALIDITY_MS,
            clock: Arc::new(SystemClock),
        })
    }

    /// Overrides the clock used for lease and deadline validation.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Overrides the minimum remaining credential validity requested per
    /// attempt.
    pub fn with_credential_minimum_validity_ms(mut self, minimum_validity_ms: u64) -> Self {
        self.credential_minimum_validity_ms = minimum_validity_ms;
        self
    }

    /// Returns the injected transport for deterministic request assertions.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    fn build_payload(
        &self,
        request: &ProviderRequest,
        session: &SessionId,
    ) -> Result<Value, ProviderError> {
        let tool_names = super::tool_names::ToolNames::new(request);
        let wire_request = tool_names.project(request);
        let request = wire_request.as_ref();
        validate_request(&self.config, request)?;
        let input = translate_history(&request.messages)?;

        let mut payload = json!({
            "model": self.config.model.as_str(),
            "input": input,
            "stream": true,
            "store": false,
            "include": ["reasoning.encrypted_content"],
        });
        let object = payload
            .as_object_mut()
            .expect("Responses payload is an object");
        if self
            .config
            .capabilities
            .cache_contract()
            .behavior
            .supports_stable_prefix()
        {
            // OpenAI combines this routing partition with the exact prompt
            // prefix. Keep it stable across prefix/history changes; the
            // complete CacheIdentity remains attached to the request for
            // Runtime correlation.
            let cache_key = request
                .cache_identity
                .as_ref()
                .map(|identity| identity.wire_cache_key().as_str())
                .unwrap_or_else(|| session.as_str());
            object.insert(
                "prompt_cache_key".into(),
                Value::String(cache_key.to_owned()),
            );
        }
        if !request.tools.is_empty() {
            object.insert(
                "tools".into(),
                Value::Array(
                    request
                        .tools
                        .iter()
                        .map(|tool| {
                            json!({
                                "type": "function",
                                "name": tool.name,
                                "description": tool.description,
                                "parameters": tool.input_schema,
                            })
                        })
                        .collect(),
                ),
            );
        }
        if !request.hosted_tools.is_empty() {
            object.insert(
                "include".into(),
                json!([
                    "reasoning.encrypted_content",
                    "web_search_call.action.sources"
                ]),
            );
            let tools = object.entry("tools").or_insert_with(|| json!([]));
            tools
                .as_array_mut()
                .expect("tools is an array")
                .push(json!({"type": "web_search"}));
        }
        if !request.tools.is_empty() || request.tool_choice != ToolChoice::Auto {
            object.insert(
                "tool_choice".into(),
                match &request.tool_choice {
                    ToolChoice::Auto => json!("auto"),
                    ToolChoice::None => json!("none"),
                    ToolChoice::Required => json!("required"),
                    ToolChoice::Named(name) => json!({
                        "type": "function",
                        "name": name,
                    }),
                },
            );
        }

        if let Some(temperature) = request.sampling.temperature {
            object.insert("temperature".into(), json!(temperature));
        }
        if let Some(top_p) = request.sampling.top_p {
            object.insert("top_p".into(), json!(top_p));
        }
        if let Some(max_output_tokens) = request.max_output_tokens {
            object.insert("max_output_tokens".into(), json!(max_output_tokens));
        }
        if !request.stop.is_empty() {
            object.insert("stop".into(), json!(request.stop));
        }
        if let Some(reasoning) = &request.reasoning {
            let mut value = Map::new();
            if let Some(effort) = &reasoning.effort {
                value.insert("effort".into(), Value::String(effort.clone()));
            }
            object.insert("reasoning".into(), Value::Object(value));
        }
        if let Some(structured) = &request.structured_output {
            object.insert(
                "text".into(),
                json!({
                    "format": {
                        "type": "json_schema",
                        "name": structured.name.as_deref().unwrap_or("response"),
                        "schema": structured.schema,
                        "strict": true,
                    },
                }),
            );
        }
        Ok(payload)
    }

    async fn acquire_credential(
        &self,
        ctx: &ProviderCallContext,
    ) -> Result<Option<ProviderCredentialLease>, ProviderError> {
        let Some(source) = self.credential_source.as_ref() else {
            return Ok(None);
        };
        let acquire = source.acquire(
            &self.credential_target,
            self.credential_minimum_validity_ms,
            &ctx.cancel,
            ctx.deadline,
        );
        tokio::pin!(acquire);
        let lease = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return Err(credential_error(ProviderCredentialError::Cancelled));
            }
            _ = wait_for_deadline(ctx.deadline, self.clock.as_ref()) => {
                return Err(credential_error(ProviderCredentialError::Timeout));
            }
            result = &mut acquire => result.map_err(credential_error)?,
        };
        if lease.expires_at().is_some_and(|expiry| {
            expiry
                < self
                    .clock
                    .now()
                    .plus_millis(self.credential_minimum_validity_ms)
        }) {
            return Err(credential_error(ProviderCredentialError::InvalidLease));
        }
        Ok(Some(lease))
    }
}

/// The generic Responses adapter emits only the implicit routing key. Explicit
/// breakpoint fields are model- and endpoint-scoped and are not emitted here.
/// The official OpenAI endpoint is the sole adapter/endpoint combination whose
/// configured synthetic-maintenance conformance may survive normalization;
/// every other endpoint remains observation-only until it has a dedicated,
/// independently verified adapter contract.
fn normalize_cache_capabilities(capabilities: &mut Capabilities, base_url: &str) {
    // This generic Responses adapter emits only an implicit routing key. Keep
    // the normalized contract fail-closed rather than retaining
    // explicit/resource metadata that is absent from the wire. Maintenance and
    // conformance are retained only for the exact official endpoint below.
    let configured = capabilities.cache_contract.take();
    let behavior = configured
        .as_ref()
        .map(|contract| contract.behavior)
        .unwrap_or_else(|| capabilities.prompt_cache.behavior());
    let mut contract = configured.unwrap_or_else(|| {
        let mut contract = ProviderCacheContract::from_control(capabilities.prompt_cache);
        contract.evidence.stream = capabilities.cache;
        contract
    });
    contract.retention = Default::default();
    contract.key_revision = None;
    // `translate_history` renders every system message as an input item where it stands.
    contract.trailing_system = TrailingSystemPlacement::InPlace;
    if !is_official_openai_responses_base_url(base_url) {
        contract.maintenance.clear();
        contract.conformance = None;
    }
    contract.resource_operations.clear();
    contract.evidence.resource_operations = false;
    contract.evidence.cache_scoped_errors = false;
    contract.evidence.stream &= capabilities.cache;
    match behavior {
        ProviderCacheBehavior::Unsupported => {
            contract.behavior = ProviderCacheBehavior::Unsupported;
            capabilities.prompt_cache = PromptCacheControl::None;
        }
        ProviderCacheBehavior::ImplicitPrefix
        | ProviderCacheBehavior::ExplicitBreakpoint { .. }
        | ProviderCacheBehavior::ExplicitResource => {
            contract.behavior = ProviderCacheBehavior::ImplicitPrefix;
            capabilities.prompt_cache = PromptCacheControl::Implicit;
        }
    }
    capabilities.cache_contract = Some(contract);
    capabilities.normalize_cache_contract();
}

/// Returns whether `base_url` is exactly the official OpenAI Responses base
/// URL, allowing only one harmless trailing slash. Deliberately avoid URL
/// parsing/canonicalization here: paths, hosts, schemes, ports, credentials,
/// and query/fragment lookalikes must not inherit official conformance.
fn is_official_openai_responses_base_url(base_url: &str) -> bool {
    base_url == OFFICIAL_OPENAI_RESPONSES_BASE_URL
        || base_url.strip_suffix('/') == Some(OFFICIAL_OPENAI_RESPONSES_BASE_URL)
}

fn default_credential_target() -> ProviderCredentialTarget {
    ProviderCredentialTarget::new("xai-responses")
        .expect("static Responses credential target is valid")
}

fn validate_config(config: &ResponsesConfig) -> Result<(), ProviderError> {
    if config.model.as_str().trim().is_empty() {
        return Err(bad_request("Responses model id must not be empty"));
    }
    Ok(())
}

fn validated_responses_url(base_url: &str) -> Result<String, ProviderError> {
    let base = base_url.trim_end_matches('/');
    let authority_and_path = base
        .strip_prefix("https://")
        .or_else(|| base.strip_prefix("http://"))
        .ok_or_else(|| bad_request("invalid Responses base URL"))?;
    let authority = authority_and_path.split('/').next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || base.contains(char::is_whitespace)
        || base.contains('?')
        || base.contains('#')
        || authority_and_path
            .split('/')
            .skip(1)
            .any(|segment| matches!(segment, "." | ".."))
    {
        return Err(bad_request("invalid Responses base URL"));
    }
    Ok(format!("{base}/{RESPONSES_PATH}"))
}

fn validate_request(
    config: &ResponsesConfig,
    request: &ProviderRequest,
) -> Result<(), ProviderError> {
    super::hosted::validate_tools(request)?;
    request
        .validate_cache_identity()
        .map_err(|error| bad_request(&error))?;
    if request.model != config.model {
        return Err(bad_request(
            "Responses request model does not match adapter model",
        ));
    }
    let unsupported = config.capabilities.unsupported_for(request);
    if !unsupported.is_empty() {
        return Err(ProviderError::unsupported(&unsupported));
    }
    if request
        .max_output_tokens
        .zip(config.capabilities.max_output_tokens)
        .is_some_and(|(requested, maximum)| requested > maximum)
    {
        return Err(bad_request(
            "Responses output-token limit exceeds model capability",
        ));
    }
    if request.messages.len() > MAX_MESSAGES {
        return Err(bad_request("Responses request has too many messages"));
    }
    if !request.vendor_extensions.is_null()
        && request
            .vendor_extensions
            .as_object()
            .is_none_or(|object| !object.is_empty())
    {
        return Err(ProviderError::new(
            ProviderErrorKind::Unsupported,
            "Responses vendor overrides are not supported",
        ));
    }
    if let Some(reasoning) = &request.reasoning {
        if reasoning.max_tokens.is_some() {
            return Err(ProviderError::new(
                ProviderErrorKind::Unsupported,
                "Responses reasoning token budgets are not supported",
            ));
        }
        if let Some(effort) = reasoning.effort.as_deref() {
            if effort.trim().is_empty() || effort.chars().count() > MAX_REASONING_EFFORT_CHARS {
                return Err(bad_request("Responses reasoning effort is invalid"));
            }
        }
    }
    let named_tool_missing = match &request.tool_choice {
        ToolChoice::Named(name) => !request.tools.iter().any(|tool| &tool.name == name),
        ToolChoice::Auto | ToolChoice::None | ToolChoice::Required => false,
    };
    if named_tool_missing {
        return Err(bad_request("named Responses tool is not declared"));
    }
    for tool in &request.tools {
        validate_bounded_name(&tool.name, "Responses tool name")?;
        validate_text(&tool.description, "Responses tool description")?;
        if !tool.input_schema.is_object() {
            return Err(bad_request(
                "Responses tool parameters must be a JSON schema object",
            ));
        }
    }
    if let Some(structured) = &request.structured_output {
        if let Some(name) = structured.name.as_deref() {
            validate_bounded_name(name, "Responses structured output name")?;
        }
        if !structured.schema.is_object() {
            return Err(bad_request("Responses structured schema must be an object"));
        }
    }
    let part_count = request
        .messages
        .iter()
        .try_fold(0usize, |count, message| {
            count.checked_add(message.content.len())
        })
        .ok_or_else(|| bad_request("Responses request content exceeds its bound"))?;
    if part_count > MAX_CONTENT_PARTS {
        return Err(bad_request("Responses request has too many content parts"));
    }
    Ok(())
}

fn translate_history(messages: &[Message]) -> Result<Vec<Value>, ProviderError> {
    let mut input = Vec::new();
    let mut calls = BTreeMap::<String, String>::new();
    let mut results = BTreeSet::new();

    for message in messages {
        match message.role {
            Role::System => {
                let text = text_only_message(&message.content, "Responses system instruction")?;
                if !text.is_empty() {
                    input.push(json!({"role": "system", "content": text}));
                }
            }
            Role::User => {
                let content = input_content(&message.content, "Responses user input")?;
                if content_is_empty(&content) {
                    return Err(bad_request("Responses user input must not be empty"));
                }
                input.push(json!({"role": "user", "content": content}));
            }
            Role::Assistant => {
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } => {
                            validate_text(text, "Responses assistant text")?;
                            if !text.is_empty() {
                                input.push(json!({"role": "assistant", "content": text}));
                            }
                        }
                        ContentPart::Reasoning {
                            text,
                            redacted,
                            signature,
                            ..
                        } => {
                            validate_text(text, "Responses reasoning summary")?;
                            if let Some(signature) = signature {
                                validate_signature(signature)?;
                            }
                            let mut item = json!({"type": "reasoning", "summary": []});
                            if !redacted && !text.is_empty() {
                                item["summary"] = json!([{
                                    "type": "summary_text",
                                    "text": text,
                                }]);
                            }
                            if let Some(signature) = signature {
                                item["encrypted_content"] = Value::String(signature.clone());
                            }
                            if !item["summary"].as_array().is_some_and(Vec::is_empty)
                                || signature.is_some()
                            {
                                input.push(item);
                            }
                        }
                        ContentPart::ToolCall(call) => {
                            validate_bounded_name(&call.name, "Responses function name")?;
                            validate_bounded_name(call.id.as_str(), "Responses function call id")?;
                            let arguments =
                                serde_json::to_string(&call.arguments).map_err(|_| {
                                    bad_request("Responses function arguments are invalid")
                                })?;
                            if arguments.len() > MAX_ARGUMENT_BYTES || !call.arguments.is_object() {
                                return Err(bad_request(
                                    "Responses function arguments must be a bounded JSON object",
                                ));
                            }
                            if calls
                                .insert(call.id.as_str().to_owned(), call.name.clone())
                                .is_some()
                            {
                                return Err(compatibility_error());
                            }
                            input.push(json!({
                                "type": "function_call",
                                "call_id": call.id.as_str(),
                                "name": call.name,
                                "arguments": arguments,
                            }));
                        }
                        ContentPart::Image { .. }
                        | ContentPart::Audio { .. }
                        | ContentPart::ToolResult(_) => {
                            return Err(bad_request(
                                "unsupported Responses assistant content in canonical history",
                            ));
                        }
                    }
                }
            }
            Role::Tool => {
                for part in &message.content {
                    let ContentPart::ToolResult(result) = part else {
                        return Err(compatibility_error());
                    };
                    let call_id = result.call_id.as_str();
                    let Some(call_name) = calls.get(call_id) else {
                        return Err(compatibility_error());
                    };
                    if call_name != &result.name || !results.insert(call_id.to_owned()) {
                        return Err(compatibility_error());
                    }
                    let output = function_result_output(&result.content)?;
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": output,
                    }));
                }
            }
        }
    }
    Ok(input)
}

fn text_only_message(parts: &[ContentPart], label: &'static str) -> Result<String, ProviderError> {
    let mut text = Vec::new();
    for part in parts {
        let ContentPart::Text { text: value } = part else {
            return Err(bad_request(format!("{label} supports only text content")));
        };
        validate_text(value, label)?;
        if !value.is_empty() {
            text.push(value.as_str());
        }
    }
    Ok(text.join("\n"))
}

fn input_content(parts: &[ContentPart], label: &'static str) -> Result<Value, ProviderError> {
    if parts
        .iter()
        .all(|part| matches!(part, ContentPart::Text { .. }))
    {
        return Ok(Value::String(text_only_message(parts, label)?));
    }
    let mut content = Vec::new();
    for part in parts {
        match part {
            ContentPart::Text { text } => {
                validate_text(text, label)?;
                if !text.is_empty() {
                    content.push(json!({"type": "input_text", "text": text}));
                }
            }
            ContentPart::Audio { url, .. } => {
                content.push(json!({"type": "input_audio", "audio_url": url}));
            }
            ContentPart::Image { url, detail } => {
                validate_image(url, detail.as_deref())?;
                let mut image = json!({
                    "type": "input_image",
                    "image_url": url,
                });
                if let Some(detail) = detail {
                    image["detail"] = Value::String(detail.clone());
                }
                content.push(image);
            }
            _ => return Err(bad_request("unsupported Responses input content")),
        }
    }
    Ok(Value::Array(content))
}

fn function_result_output(parts: &[ContentPart]) -> Result<Value, ProviderError> {
    // Audio-bearing results use the same ordered input list as user messages.
    // Keep the legacy string and grouped image shapes for existing histories.
    if parts
        .iter()
        .any(|part| matches!(part, ContentPart::Audio { .. }))
    {
        return input_content(parts, "Responses function result");
    }
    let mut has_image = false;
    let mut content = Vec::new();
    let mut text = Vec::new();
    for part in parts {
        match part {
            ContentPart::Text { text: value } => {
                validate_text(value, "Responses function result")?;
                text.push(value.as_str());
            }
            ContentPart::Image { url, detail } => {
                has_image = true;
                validate_image(url, detail.as_deref())?;
                let mut image = json!({
                    "type": "input_image",
                    "image_url": url,
                });
                if let Some(detail) = detail {
                    image["detail"] = Value::String(detail.clone());
                }
                content.push(image);
            }
            _ => return Err(bad_request("unsupported Responses function result content")),
        }
    }
    if !has_image {
        return Ok(Value::String(text.join("\n")));
    }
    if !text.is_empty() {
        content.insert(0, json!({"type": "input_text", "text": text.join("\n")}));
    }
    Ok(Value::Array(content))
}

fn content_is_empty(value: &Value) -> bool {
    match value {
        Value::String(text) => text.is_empty(),
        Value::Array(parts) => parts.is_empty(),
        _ => false,
    }
}

fn validate_image(url: &str, detail: Option<&str>) -> Result<(), ProviderError> {
    if url.is_empty() || url.chars().count() > MAX_TEXT_CHARS || url.contains(char::is_whitespace) {
        return Err(bad_request("invalid Responses image reference"));
    }
    if detail.is_some_and(|detail| {
        detail.is_empty() || detail.chars().count() > 32 || detail.contains(char::is_whitespace)
    }) {
        return Err(bad_request("invalid Responses image detail"));
    }
    Ok(())
}

fn validate_text(text: &str, label: &'static str) -> Result<(), ProviderError> {
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(bad_request(format!("{label} exceeds its bound")));
    }
    Ok(())
}

fn validate_signature(signature: &str) -> Result<(), ProviderError> {
    if signature.is_empty() || signature.chars().count() > MAX_SIGNATURE_CHARS {
        return Err(compatibility_error());
    }
    Ok(())
}

fn validate_bounded_name(value: &str, label: &'static str) -> Result<(), ProviderError> {
    if value.is_empty() || value.chars().count() > MAX_TOOL_NAME_CHARS {
        return Err(bad_request(format!("{label} is invalid")));
    }
    Ok(())
}

fn bad_request(message: impl Into<String>) -> ProviderError {
    ProviderError::new(ProviderErrorKind::BadRequest, message)
}

fn compatibility_error() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::BadRequest,
        "Responses signed continuation is incomplete or out of order",
    )
}

async fn wait_for_deadline(deadline: Deadline, clock: &dyn Clock) {
    match deadline.remaining_millis(clock) {
        Some(0) => {}
        Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        None => pending::<()>().await,
    }
}

fn credential_error(error: ProviderCredentialError) -> ProviderError {
    let kind = match error {
        ProviderCredentialError::Cancelled => ProviderErrorKind::Cancelled,
        ProviderCredentialError::Timeout => ProviderErrorKind::Timeout,
        ProviderCredentialError::InvalidTarget
        | ProviderCredentialError::InvalidRevision
        | ProviderCredentialError::Unavailable
        | ProviderCredentialError::RefreshFailed
        | ProviderCredentialError::InvalidLease => ProviderErrorKind::Auth,
    };
    ProviderError::new(kind, error.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn classify_auth_rejection(
    source: Arc<dyn ProviderCredentialSource>,
    target: ProviderCredentialTarget,
    rejected_revision: ProviderCredentialRevision,
    cancel: &Cancellation,
    deadline: Deadline,
    clock: Arc<dyn Clock>,
) -> ProviderError {
    let invalidate = source.invalidate(
        &target,
        &rejected_revision,
        ProviderAuthRejection::Unauthorized,
        cancel,
        deadline,
    );
    tokio::pin!(invalidate);
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return credential_error(ProviderCredentialError::Cancelled);
        }
        _ = wait_for_deadline(deadline, clock.as_ref()) => {
            return credential_error(ProviderCredentialError::Timeout);
        }
        result = &mut invalidate => match result {
            Ok(outcome) => outcome,
            Err(error) => return credential_error(error),
        },
    };
    let error = ProviderError::new(
        ProviderErrorKind::Auth,
        "Responses provider authentication rejected",
    );
    if outcome == CredentialInvalidation::ReplacementPossible {
        error.with_credential_recovery(ProviderCredentialRecovery::RetryWithRenewedCredential)
    } else {
        error
    }
}

fn sanitize_transport_error(
    error: ProviderError,
    credentials: &RequestCredentials,
) -> ProviderError {
    let message = match error.kind {
        ProviderErrorKind::Unavailable => "Responses provider route unavailable",
        ProviderErrorKind::Network => "Responses provider network failure",
        ProviderErrorKind::Timeout => "Responses provider deadline elapsed",
        ProviderErrorKind::RateLimited => "Responses provider rate limit exceeded",
        ProviderErrorKind::Auth => "Responses provider authentication rejected",
        ProviderErrorKind::BadRequest => "Responses provider rejected the request",
        ProviderErrorKind::MalformedStream => "Responses provider stream was malformed",
        ProviderErrorKind::Server => "Responses provider service failure",
        ProviderErrorKind::Cancelled => "Responses provider request cancelled",
        ProviderErrorKind::Unsupported => "Responses provider feature is unsupported",
        ProviderErrorKind::CacheExpired => "Responses provider cache identity expired",
        ProviderErrorKind::LimitExhausted => "Responses provider usage limit exhausted",
    };
    error_redaction::sanitize_with_message(error, message, credentials)
}

fn push_utf8(pending_bytes: &mut Vec<u8>, chunk: &[u8]) -> Result<Option<String>, ProviderError> {
    pending_bytes.extend_from_slice(chunk);
    if pending_bytes.len() > MAX_SSE_BUFFER_BYTES {
        return Err(malformed("Responses stream buffer exceeded its bound"));
    }
    match std::str::from_utf8(pending_bytes) {
        Ok(text) => {
            let text = text.to_owned();
            pending_bytes.clear();
            Ok((!text.is_empty()).then_some(text))
        }
        Err(error) if error.error_len().is_none() => {
            let valid = error.valid_up_to();
            if valid == 0 {
                return Ok(None);
            }
            let text = std::str::from_utf8(&pending_bytes[..valid])
                .expect("validated UTF-8 prefix")
                .to_owned();
            pending_bytes.drain(..valid);
            Ok(Some(text))
        }
        Err(_) => Err(malformed("Responses stream contained invalid UTF-8")),
    }
}

fn malformed(message: &'static str) -> ProviderError {
    ProviderError::new(ProviderErrorKind::MalformedStream, message)
}

fn unsupported_hosted_item(_item_type: &str) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Unsupported,
        "Responses hosted tools are unsupported",
    )
}

fn decode_event(data: &str, event_name: Option<&str>) -> Result<Value, ProviderError> {
    if data.len() > MAX_SSE_BUFFER_BYTES {
        return Err(malformed("Responses stream event exceeded its bound"));
    }
    let mut value: Value =
        serde_json::from_str(data).map_err(|_| malformed("invalid Responses stream event"))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| malformed("Responses stream event was not an object"))?;
    if !object.contains_key("type") {
        let Some(event_name) = event_name else {
            return Err(malformed("Responses stream event has no type"));
        };
        object.insert("type".into(), Value::String(event_name.to_owned()));
    }
    if object.get("type").and_then(Value::as_str).is_none() {
        return Err(malformed("Responses stream event type was invalid"));
    }
    Ok(value)
}

fn required_string(value: &Value, field: &str) -> Result<String, ProviderError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| malformed("Responses stream event string field was missing"))
}

fn optional_string(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(Value::as_str).map(str::to_owned)
}

fn optional_code(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(|value| {
        value
            .as_str()
            .map(str::to_owned)
            .or_else(|| value.as_u64().map(|number| number.to_string()))
    })
}

fn optional_u32(value: &Value, field: &str) -> Result<Option<u32>, ProviderError> {
    let Some(number) = value.get(field) else {
        return Ok(None);
    };
    let number = number
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| malformed("Responses stream index was invalid"))?;
    Ok(Some(number))
}

fn required_u32(value: &Value, field: &str) -> Result<u32, ProviderError> {
    optional_u32(value, field)?.ok_or_else(|| malformed("Responses stream index was missing"))
}

fn event_type(value: &Value) -> Result<&str, ProviderError> {
    value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("Responses stream event type was missing"))
}

#[derive(Debug)]
struct ToolSlot {
    item_id: Option<String>,
    call_id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
struct ReasoningSlot {
    text: String,
    signature: Option<String>,
    signature_emitted: bool,
}

#[derive(Debug)]
enum PendingTerminal {
    Finish(FinishReason),
    Error(ProviderError),
}

#[derive(Debug, Default)]
struct StreamState {
    credentials: RequestCredentials,
    terminal_output: TerminalOutputPolicy,
    buffer_text: bool,
    tools: BTreeMap<u32, ToolSlot>,
    tool_by_item_id: BTreeMap<String, u32>,
    tool_by_call_id: BTreeMap<String, u32>,
    next_tool_index: u32,
    reasoning: BTreeMap<u32, ReasoningSlot>,
    text: BTreeMap<(u32, u32), String>,
    emitted_text: std::collections::BTreeSet<u32>,
    /// Hosted-search sources an earlier output item of this response linked.
    linked_sources: std::collections::BTreeSet<String>,
    searches: std::collections::BTreeSet<u32>,
    reported_searches: Option<u64>,
    pending_terminal: Option<PendingTerminal>,
    event_count: usize,
    usage_reported: bool,
    saw_function_call: bool,
    saw_semantic_event: bool,
}

impl StreamState {
    fn add_tool_item(
        &mut self,
        output_index: u32,
        item: &Value,
        out: &mut Vec<ProviderStreamEvent>,
    ) -> Result<(), ProviderError> {
        if self.tools.len() >= MAX_TOOL_CALLS {
            return Err(malformed(
                "Responses stream emitted too many function calls",
            ));
        }
        if self
            .tools
            .values()
            .any(|slot| slot.item_id.as_deref() == Some(item_id(item)))
        {
            return Err(malformed("Responses stream repeated a function-call item"));
        }
        let call_id = optional_string(item, "call_id")
            .or_else(|| optional_string(item, "id"))
            .ok_or_else(|| malformed("Responses function call id was missing"))?;
        let name = required_string(item, "name")?;
        validate_bounded_name(&call_id, "Responses function call id")
            .map_err(|_| malformed("Responses function call id was invalid"))?;
        validate_bounded_name(&name, "Responses function name")
            .map_err(|_| malformed("Responses function name was invalid"))?;
        if self.tool_by_call_id.contains_key(&call_id) {
            return Err(malformed("Responses stream repeated a function call id"));
        }
        let item_id = optional_string(item, "id");
        if let Some(item_id) = item_id.as_deref() {
            validate_bounded_name(item_id, "Responses function item id")
                .map_err(|_| malformed("Responses function item id was invalid"))?;
        }
        let arguments = optional_string(item, "arguments").unwrap_or_default();
        if arguments.len() > MAX_ARGUMENT_BYTES {
            return Err(malformed(
                "Responses function arguments exceeded their bound",
            ));
        }
        let index = self.next_tool_index;
        self.next_tool_index = self
            .next_tool_index
            .checked_add(1)
            .ok_or_else(|| malformed("Responses stream emitted too many function calls"))?;
        if self
            .tools
            .insert(
                output_index,
                ToolSlot {
                    item_id: item_id.clone(),
                    call_id: call_id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                },
            )
            .is_some()
        {
            return Err(malformed("Responses stream repeated an output index"));
        }
        if let Some(item_id) = item_id {
            self.tool_by_item_id.insert(item_id, index);
        }
        self.tool_by_call_id.insert(call_id.clone(), index);
        out.push(ProviderStreamEvent::ToolCallDelta {
            index,
            id: Some(call_id),
            name: Some(name),
            arguments_fragment: arguments,
        });
        self.saw_function_call = true;
        self.saw_semantic_event = true;
        Ok(())
    }

    fn resolve_tool_index(&self, event: &Value) -> Result<u32, ProviderError> {
        if let Some(output_index) = optional_u32(event, "output_index")? {
            if let Some(slot) = self.tools.get(&output_index) {
                return self
                    .tool_by_call_id
                    .get(&slot.call_id)
                    .copied()
                    .ok_or_else(|| malformed("Responses function argument had no active call"));
            }
        }
        if let Some(item_id) = optional_string(event, "item_id") {
            if let Some(index) = self.tool_by_item_id.get(&item_id) {
                return Ok(*index);
            }
        }
        Err(malformed("Responses function argument had no active call"))
    }

    fn tool_by_normalized_index_mut(&mut self, index: u32) -> Option<&mut ToolSlot> {
        self.tools.values_mut().find(|slot| {
            self.tool_by_call_id
                .get(&slot.call_id)
                .copied()
                .is_some_and(|mapped| mapped == index)
        })
    }

    fn append_tool_arguments(
        &mut self,
        index: u32,
        fragment: &str,
        full: bool,
        out: &mut Vec<ProviderStreamEvent>,
    ) -> Result<(), ProviderError> {
        let slot = self
            .tool_by_normalized_index_mut(index)
            .ok_or_else(|| malformed("Responses function argument had no active call"))?;
        let emitted = if full {
            if fragment == slot.arguments {
                String::new()
            } else if fragment.starts_with(&slot.arguments) {
                fragment[slot.arguments.len()..].to_owned()
            } else {
                return Err(malformed("Responses function arguments changed order"));
            }
        } else {
            fragment.to_owned()
        };
        if slot.arguments.len().saturating_add(emitted.len()) > MAX_ARGUMENT_BYTES {
            return Err(malformed(
                "Responses function arguments exceeded their bound",
            ));
        }
        if !emitted.is_empty() {
            slot.arguments.push_str(&emitted);
            out.push(ProviderStreamEvent::ToolCallDelta {
                index,
                id: None,
                name: None,
                arguments_fragment: emitted,
            });
            self.saw_semantic_event = true;
        }
        Ok(())
    }

    fn validate_tools(&self) -> Result<(), ProviderError> {
        for slot in self.tools.values() {
            if slot.arguments.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&slot.arguments)
                .map_err(|_| malformed("Responses function arguments were malformed"))?;
            if !value.is_object() {
                return Err(malformed("Responses function arguments were not an object"));
            }
        }
        Ok(())
    }
}

fn item_id(item: &Value) -> &str {
    item.get("id").and_then(Value::as_str).unwrap_or_default()
}

fn append_text_delta(
    state: &mut StreamState,
    text_index: (u32, u32),
    text: String,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    validate_text(&text, "Responses output text")?;
    if text.is_empty() {
        return Ok(());
    }
    let existing = state.text.entry(text_index).or_default();
    if existing.len().saturating_add(text.len()) > MAX_TEXT_CHARS {
        return Err(malformed("Responses output text exceeded its bound"));
    }
    existing.push_str(&text);
    if !state.buffer_text {
        out.push(ProviderStreamEvent::TextDelta { text });
    }
    state.saw_semantic_event = true;
    Ok(())
}

fn append_text_done(
    state: &mut StreamState,
    text_index: (u32, u32),
    full_text: String,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    validate_text(&full_text, "Responses output text")?;
    let existing = state.text.entry(text_index).or_default();
    let suffix = if full_text == *existing {
        String::new()
    } else if full_text.starts_with(existing.as_str()) {
        full_text[existing.len()..].to_owned()
    } else {
        return Err(malformed("Responses output text changed order"));
    };
    if existing.len().saturating_add(suffix.len()) > MAX_TEXT_CHARS {
        return Err(malformed("Responses output text exceeded its bound"));
    }
    if !suffix.is_empty() {
        existing.push_str(&suffix);
        if !state.buffer_text {
            out.push(ProviderStreamEvent::TextDelta { text: suffix });
        }
        state.saw_semantic_event = true;
    }
    Ok(())
}

fn reasoning_summary_text(item: &Value) -> Result<String, ProviderError> {
    let Some(summary) = item.get("summary") else {
        return Ok(String::new());
    };
    let Some(summary) = summary.as_array() else {
        return Err(malformed("Responses reasoning summary was invalid"));
    };
    let mut text = String::new();
    for part in summary {
        if part.get("type").and_then(Value::as_str) != Some("summary_text")
            && part.get("type").and_then(Value::as_str) != Some("reasoning_text")
        {
            continue;
        }
        let value = required_string(part, "text")?;
        text.push_str(&value);
    }
    validate_text(&text, "Responses reasoning summary")?;
    Ok(text)
}

fn append_reasoning_delta(
    state: &mut StreamState,
    output_index: u32,
    text: String,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    validate_text(&text, "Responses reasoning summary")?;
    if text.is_empty() {
        return Ok(());
    }
    let slot = state.reasoning.entry(output_index).or_default();
    if slot.text.len().saturating_add(text.len()) > MAX_TEXT_CHARS {
        return Err(malformed("Responses reasoning summary exceeded its bound"));
    }
    slot.text.push_str(&text);
    out.push(ProviderStreamEvent::ReasoningDelta {
        text,
        redacted: false,
        signature: None,
    });
    state.saw_semantic_event = true;
    Ok(())
}

fn finish_reasoning_item(
    state: &mut StreamState,
    output_index: u32,
    item: &Value,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    let summary = reasoning_summary_text(item)?;
    let slot = state.reasoning.entry(output_index).or_default();
    let suffix = if summary == slot.text {
        String::new()
    } else if summary.starts_with(slot.text.as_str()) {
        summary[slot.text.len()..].to_owned()
    } else {
        return Err(malformed("Responses reasoning summary changed order"));
    };
    if !suffix.is_empty() {
        slot.text.push_str(&suffix);
        out.push(ProviderStreamEvent::ReasoningDelta {
            text: suffix,
            redacted: false,
            signature: None,
        });
        state.saw_semantic_event = true;
    }
    if let Some(signature) = optional_string(item, "encrypted_content") {
        validate_signature(&signature)
            .map_err(|_| malformed("Responses encrypted reasoning was invalid"))?;
        // `encrypted_content` is an opaque blob some backends (ChatGPT/Codex)
        // re-encrypt on every serialization, so the copy in a later event —
        // e.g. the terminal `response.completed` output — need not match the
        // one streamed in `output_item.done` byte-for-byte. Keep the first
        // sealed copy; any of them replays correctly.
        if slot.signature.is_none() {
            slot.signature = Some(signature);
        }
    }
    if !slot.signature_emitted {
        if let Some(signature) = slot.signature.clone() {
            slot.signature_emitted = true;
            out.push(ProviderStreamEvent::ReasoningDelta {
                text: String::new(),
                redacted: slot.text.is_empty(),
                signature: Some(signature),
            });
            state.saw_semantic_event = true;
        }
    }
    Ok(())
}

fn flush_reasoning_signatures(state: &mut StreamState, out: &mut Vec<ProviderStreamEvent>) {
    let mut emitted = false;
    for slot in state.reasoning.values_mut() {
        if !slot.signature_emitted {
            if let Some(signature) = slot.signature.clone() {
                slot.signature_emitted = true;
                out.push(ProviderStreamEvent::ReasoningDelta {
                    text: String::new(),
                    redacted: slot.text.is_empty(),
                    signature: Some(signature),
                });
                emitted = true;
            }
        }
    }
    if emitted {
        state.saw_semantic_event = true;
    }
}

fn rendered_output_text(
    item: &Value,
    linked: &mut std::collections::BTreeSet<String>,
) -> Result<String, ProviderError> {
    let mut rendered = String::new();
    for part in item
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if part.get("type").and_then(Value::as_str) != Some("output_text") {
            continue;
        }
        let text = required_string(part, "text")?;
        let citations = part
            .get("annotations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|annotation| {
                if annotation.get("type").and_then(Value::as_str) != Some("url_citation") {
                    return None;
                }
                let start = usize::try_from(annotation.get("start_index")?.as_u64()?).ok()?;
                let end = usize::try_from(annotation.get("end_index")?.as_u64()?).ok()?;
                if start > end || end > text.chars().count() {
                    return None;
                }
                Some((
                    super::hosted::char_offset(&text, end),
                    super::hosted::source(annotation, "url")?,
                ))
            })
            .collect();
        rendered.push_str(&super::hosted::render(&text, citations, linked));
    }
    Ok(rendered)
}

fn hosted_search(
    state: &mut StreamState,
    index: u32,
    item: &Value,
    out: &mut Vec<ProviderStreamEvent>,
) {
    state.buffer_text = true;
    if !state.searches.insert(index) {
        return;
    }
    let action = &item["action"];
    let url = || action.get("url").and_then(Value::as_str).map(str::to_owned);
    let (action, query, sources) = match action.get("type").and_then(Value::as_str) {
        Some("open_page") => (
            Some(HostedSearchAction::OpenPage { url: url() }),
            None,
            Vec::new(),
        ),
        Some("find_in_page" | "find") => (
            Some(HostedSearchAction::FindInPage {
                url: url(),
                pattern: action
                    .get("pattern")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            }),
            None,
            Vec::new(),
        ),
        _ => {
            let query = action
                .get("query")
                .and_then(Value::as_str)
                .filter(|query| !query.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let queries = action
                        .get("queries")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter(|query| !query.is_empty())
                        .collect::<Vec<_>>()
                        .join("; ");
                    (!queries.is_empty()).then_some(queries)
                });
            let sources = action
                .get("sources")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|source| super::hosted::source(source, "url"))
                .collect();
            (None, query, sources)
        }
    };
    out.push(ProviderStreamEvent::HostedSearch {
        action,
        query,
        sources,
    });
    state.saw_semantic_event = true;
}

fn flush_hosted_output(state: &mut StreamState, out: &mut Vec<ProviderStreamEvent>) {
    for ((index, _), text) in &state.text {
        if state.buffer_text && !state.emitted_text.contains(index) && !text.is_empty() {
            out.push(ProviderStreamEvent::TextDelta { text: text.clone() });
        }
    }
    if let Some(count) = state
        .reported_searches
        .or((!state.searches.is_empty()).then_some(state.searches.len() as u64))
    {
        out.push(ProviderStreamEvent::Usage {
            delta: UsageDelta::new().with(CounterKind::WebSearchRequests, count),
        });
    }
}

fn handle_output_item_added(
    state: &mut StreamState,
    output_index: u32,
    item: &Value,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    let item_type = item
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("Responses output item type was missing"))?;
    match item_type {
        "message" => Ok(()),
        "reasoning" => {
            let slot = state.reasoning.entry(output_index).or_default();
            if let Some(signature) = optional_string(item, "encrypted_content") {
                validate_signature(&signature)
                    .map_err(|_| malformed("Responses encrypted reasoning was invalid"))?;
                // Keep the first sealed copy; see `finish_reasoning_item`.
                if slot.signature.is_none() {
                    slot.signature = Some(signature);
                }
            }
            Ok(())
        }
        "function_call" => state.add_tool_item(output_index, item, out),
        "web_search_call" => {
            state.buffer_text = true;
            Ok(())
        }
        "x_search_call"
        | "code_interpreter_call"
        | "file_search_call"
        | "mcp_call"
        | "computer_call" => Err(unsupported_hosted_item(item_type)),
        _ => Err(malformed("unsupported Responses output item")),
    }
}

fn handle_output_item_done(
    state: &mut StreamState,
    output_index: u32,
    item: &Value,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    let item_type = item
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("Responses output item type was missing"))?;
    match item_type {
        "message" => {
            let content = match item.get("content") {
                None => &[][..],
                Some(content) => content
                    .as_array()
                    .map(Vec::as_slice)
                    .ok_or_else(|| malformed("Responses message content was invalid"))?,
            };
            for (content_index, part) in content.iter().enumerate() {
                if part.get("type").and_then(Value::as_str) == Some("output_text") {
                    let content_index = u32::try_from(content_index)
                        .map_err(|_| malformed("Responses message content was invalid"))?;
                    append_text_done(
                        state,
                        (output_index, content_index),
                        required_string(part, "text")?,
                        out,
                    )?;
                }
            }
            if state.buffer_text && state.emitted_text.insert(output_index) {
                let text = rendered_output_text(item, &mut state.linked_sources)?;
                if !text.is_empty() {
                    out.push(ProviderStreamEvent::TextDelta { text });
                }
            }
            Ok(())
        }
        "reasoning" => finish_reasoning_item(state, output_index, item, out),
        "function_call" => {
            if !state.tools.contains_key(&output_index) {
                state.add_tool_item(output_index, item, out)?;
            } else {
                let slot = state
                    .tools
                    .get(&output_index)
                    .ok_or_else(|| malformed("Responses function call index was invalid"))?;
                let call_id = slot.call_id.clone();
                let existing_item_id = slot.item_id.clone();
                let existing_name = slot.name.clone();
                let index = state
                    .tool_by_call_id
                    .get(&call_id)
                    .copied()
                    .ok_or_else(|| malformed("Responses function call index was invalid"))?;
                if let Some(item_id) = optional_string(item, "id") {
                    if existing_item_id.as_deref() != Some(item_id.as_str()) {
                        return Err(malformed("Responses function call item id changed"));
                    }
                }
                if let Some(item_call_id) = optional_string(item, "call_id") {
                    if item_call_id != call_id {
                        return Err(malformed("Responses function call id changed"));
                    }
                }
                if let Some(name) = optional_string(item, "name") {
                    if existing_name != name {
                        return Err(malformed("Responses function call name changed"));
                    }
                }
                if let Some(arguments) = optional_string(item, "arguments") {
                    state.append_tool_arguments(index, &arguments, true, out)?;
                }
            }
            Ok(())
        }
        "web_search_call" => {
            hosted_search(state, output_index, item, out);
            Ok(())
        }
        "x_search_call"
        | "code_interpreter_call"
        | "file_search_call"
        | "mcp_call"
        | "computer_call" => Err(unsupported_hosted_item(item_type)),
        _ => Err(malformed("unsupported Responses output item")),
    }
}

fn response_usage(
    state: &mut StreamState,
    response: &Value,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    if state.usage_reported {
        return Ok(());
    }
    state.reported_searches = [
        "/usage/web_search_requests",
        "/usage/server_tool_use/web_search_requests",
        "/usage/server_side_tool_usage_details/web_search_calls",
        "/tool_usage/web_search/num_requests",
    ]
    .iter()
    .find_map(|path| response.pointer(path).and_then(Value::as_u64));
    let Some(usage) = response.get("usage") else {
        return Ok(());
    };
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let details = usage.get("input_tokens_details");
    let cached = usage
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    let written = details
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cache_write_tokens").and_then(Value::as_u64));
    // Keep UsageDelta disjoint and bounded by the provider's total input,
    // while retaining the raw optional values in CacheObservation.
    let cached_count = cached.unwrap_or_default().min(input);
    let write_count = written
        .unwrap_or_default()
        .min(input.saturating_sub(cached_count));
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let reasoning = usage
        .get("output_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default()
        .min(output);
    let mut delta = UsageDelta::new();
    let uncached = input
        .saturating_sub(cached_count)
        .saturating_sub(write_count);
    if uncached > 0 {
        delta.add(CounterKind::InputUncached, uncached);
    }
    if cached_count > 0 {
        delta.add(CounterKind::InputCached, cached_count);
    }
    if write_count > 0 {
        delta.add(CounterKind::CacheWrite, write_count);
    }
    if cached.is_some() || written.is_some() {
        out.push(ProviderStreamEvent::CacheObservation {
            read_tokens: cached,
            write_tokens: written,
        });
    }
    if output.saturating_sub(reasoning) > 0 {
        delta.add(CounterKind::Output, output.saturating_sub(reasoning));
    }
    if reasoning > 0 {
        delta.add(CounterKind::Reasoning, reasoning);
    }
    if !delta.is_empty() {
        out.push(ProviderStreamEvent::Usage { delta });
        state.saw_semantic_event = true;
    }
    state.usage_reported = true;
    Ok(())
}

fn map_response_error(code: Option<&str>) -> ProviderError {
    match code.map(str::to_ascii_lowercase).as_deref() {
        Some("401")
        | Some("403")
        | Some("unauthorized")
        | Some("unauthenticated")
        | Some("forbidden")
        | Some("authentication_error")
        | Some("invalid_api_key")
        | Some("invalid_api_key_error")
        | Some("permission_denied") => ProviderError::new(
            ProviderErrorKind::Auth,
            "Responses provider authentication rejected",
        ),
        Some("429") | Some("rate_limit_exceeded") | Some("rate_limited") => ProviderError::new(
            ProviderErrorKind::RateLimited,
            "Responses provider rate limit exceeded",
        )
        .retryable(),
        Some("400") | Some("invalid_request_error") | Some("invalid_request") => {
            bad_request("Responses provider rejected the request")
        }
        Some("408") | Some("504") | Some("timeout") | Some("deadline_exceeded") => {
            ProviderError::new(
                ProviderErrorKind::Timeout,
                "Responses provider deadline elapsed",
            )
        }
        Some("cancelled") | Some("canceled") => ProviderError::new(
            ProviderErrorKind::Cancelled,
            "Responses provider request cancelled",
        ),
        _ => ProviderError::new(
            ProviderErrorKind::Server,
            "Responses provider service failure",
        )
        .retryable(),
    }
}

fn incomplete_finish_reason(response: &Value) -> FinishReason {
    let reason = response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str);
    if reason == Some("content_filter") {
        FinishReason::ContentFilter
    } else {
        FinishReason::Length
    }
}

fn hydrate_response_output(
    state: &mut StreamState,
    response: &Value,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    let Some(output) = response.get("output") else {
        return Ok(());
    };
    let Some(output) = output.as_array() else {
        return Err(malformed("Responses terminal output was invalid"));
    };
    for (index, item) in output.iter().enumerate() {
        let output_index = u32::try_from(index)
            .map_err(|_| malformed("Responses terminal output was too large"))?;
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        match item_type {
            "message" | "reasoning" | "web_search_call" => {
                handle_output_item_done(state, output_index, item, out)?;
            }
            "function_call" => {
                handle_output_item_done(state, output_index, item, out)?;
            }
            "x_search_call"
            | "code_interpreter_call"
            | "file_search_call"
            | "mcp_call"
            | "computer_call" => return Err(unsupported_hosted_item(item_type)),
            _ => return Err(malformed("unsupported Responses terminal output item")),
        }
    }
    Ok(())
}

fn event_to_events(
    event: Value,
    state: &mut StreamState,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<(), ProviderError> {
    state.event_count = state
        .event_count
        .checked_add(1)
        .ok_or_else(|| malformed("Responses stream emitted too many events"))?;
    if state.event_count > MAX_STREAM_EVENTS {
        return Err(malformed("Responses stream emitted too many events"));
    }
    // The first terminal event closes the attempt. The ChatGPT Codex backend
    // keeps the SSE connection open after `response.completed` / `.failed`
    // and can deliver further frames before `[DONE]`; treating any of them
    // as a conflicting terminal turned a finished (or already classified
    // failed) attempt into a malformed-stream error three retries in a row.
    // Nothing after the first terminal boundary is committed: trailing text,
    // tool fragments, usage, or a second terminal are dropped, and the event
    // bound above still limits how long a misbehaving stream is drained.
    if state.pending_terminal.is_some() {
        return Ok(());
    }
    let kind = event_type(&event)?;
    match kind {
        "response.created" | "response.in_progress" | "response.queued" => {}
        "response.output_text.delta" | "response.text.delta" => {
            let output_index = optional_u32(&event, "output_index")?.unwrap_or(0);
            append_text_delta(
                state,
                (
                    output_index,
                    optional_u32(&event, "content_index")?.unwrap_or(0),
                ),
                required_string(&event, "delta")?,
                out,
            )?;
        }
        "response.output_text.done" | "response.text.done" => {
            let output_index = optional_u32(&event, "output_index")?.unwrap_or(0);
            append_text_done(
                state,
                (
                    output_index,
                    optional_u32(&event, "content_index")?.unwrap_or(0),
                ),
                required_string(&event, "text")?,
                out,
            )?;
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            let output_index = optional_u32(&event, "output_index")?.unwrap_or(0);
            append_reasoning_delta(state, output_index, required_string(&event, "delta")?, out)?;
        }
        "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {
            let output_index = optional_u32(&event, "output_index")?.unwrap_or(0);
            let mut item = json!({"summary": [{"type": "summary_text", "text": required_string(&event, "text")?}]});
            if let Some(signature) = optional_string(&event, "encrypted_content") {
                item["encrypted_content"] = Value::String(signature);
            }
            finish_reasoning_item(state, output_index, &item, out)?;
        }
        "response.output_item.added" => {
            let output_index = required_u32(&event, "output_index")?;
            let item = event
                .get("item")
                .ok_or_else(|| malformed("Responses output item was missing"))?;
            handle_output_item_added(state, output_index, item, out)?;
        }
        "response.output_item.done" => {
            let output_index = required_u32(&event, "output_index")?;
            let item = event
                .get("item")
                .ok_or_else(|| malformed("Responses output item was missing"))?;
            handle_output_item_done(state, output_index, item, out)?;
        }
        "response.function_call_arguments.delta" => {
            let index = state.resolve_tool_index(&event)?;
            state.append_tool_arguments(index, &required_string(&event, "delta")?, false, out)?;
        }
        "response.function_call_arguments.done" => {
            let index = state.resolve_tool_index(&event)?;
            state.append_tool_arguments(
                index,
                &required_string(&event, "arguments")?,
                true,
                out,
            )?;
        }
        "response.completed" => {
            let response = event
                .get("response")
                .ok_or_else(|| malformed("Responses completed event was missing response"))?;
            if state.terminal_output == TerminalOutputPolicy::Reconcile {
                hydrate_response_output(state, response, out)?;
            }
            flush_reasoning_signatures(state, out);
            response_usage(state, response, out)?;
            flush_hosted_output(state, out);
            state.validate_tools()?;
            let reason = if state.saw_function_call {
                FinishReason::ToolCalls
            } else {
                FinishReason::Stop
            };
            state.pending_terminal = Some(PendingTerminal::Finish(reason));
        }
        "response.incomplete" => {
            let response = event
                .get("response")
                .ok_or_else(|| malformed("Responses incomplete event was missing response"))?;
            if state.terminal_output == TerminalOutputPolicy::Reconcile {
                hydrate_response_output(state, response, out)?;
            }
            flush_reasoning_signatures(state, out);
            response_usage(state, response, out)?;
            flush_hosted_output(state, out);
            state.validate_tools()?;
            state.pending_terminal =
                Some(PendingTerminal::Finish(incomplete_finish_reason(response)));
        }
        "response.failed" => {
            let response = event.get("response").unwrap_or(&Value::Null);
            if response.is_object() {
                response_usage(state, response, out)?;
            }
            let code = response.get("error").and_then(|error| {
                optional_code(error, "code")
                    .or_else(|| optional_code(error, "type"))
                    .or_else(|| optional_code(error, "status"))
            });
            state.pending_terminal = Some(PendingTerminal::Error(error_redaction::with_reason(
                map_response_error(code.as_deref()),
                response
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str),
                &state.credentials,
            )));
        }
        "error" => {
            let code = optional_code(&event, "code").or_else(|| optional_code(&event, "status"));
            state.pending_terminal = Some(PendingTerminal::Error(error_redaction::with_reason(
                map_response_error(code.as_deref()),
                event.get("message").and_then(Value::as_str),
                &state.credentials,
            )));
        }
        // Unknown additive events carry no canonical content and are ignored.
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn take_terminal(
    state: &mut StreamState,
    source: Option<Arc<dyn ProviderCredentialSource>>,
    target: ProviderCredentialTarget,
    rejected_revision: Option<ProviderCredentialRevision>,
    cancel: &Cancellation,
    deadline: Deadline,
    clock: Arc<dyn Clock>,
) -> Result<ProviderStreamEvent, ProviderError> {
    match state.pending_terminal.take() {
        Some(PendingTerminal::Finish(reason)) => Ok(ProviderStreamEvent::Finish { reason }),
        Some(PendingTerminal::Error(error))
            if error.kind == ProviderErrorKind::Auth
                && !state.saw_semantic_event
                && source.is_some()
                && rejected_revision.is_some() =>
        {
            let rejected = classify_auth_rejection(
                source.expect("source checked"),
                target,
                rejected_revision.expect("revision checked"),
                cancel,
                deadline,
                clock,
            )
            .await;
            Ok(ProviderStreamEvent::Error {
                error: error_redaction::carry_auth_reason(rejected, &error, &state.credentials),
            })
        }
        Some(PendingTerminal::Error(error)) => Ok(ProviderStreamEvent::Error { error }),
        None => Err(malformed("Responses stream ended without a terminal event")),
    }
}

#[async_trait]
impl<T: HttpTransport> Provider for ResponsesProvider<T> {
    fn credential_binding(
        &self,
    ) -> Option<agent_runtime_core::provider_credential::CredentialBinding<'_>> {
        self.credential_source
            .as_ref()
            .map(|source| source.binding(&self.credential_target))
    }

    fn pre_output_replay_safe(&self, request: &ProviderRequest) -> bool {
        request.hosted_tools.iter().all(|tool| {
            matches!(
                tool,
                agent_runtime_core::provider::HostedTool::WebSearch { .. }
            )
        })
    }

    fn describe(&self) -> Vec<ModelDescriptor> {
        vec![ModelDescriptor {
            id: self.config.model.clone(),
            display_name: self.config.model.to_string(),
            vendor: "responses".into(),
            capabilities: self.config.capabilities.clone(),
        }]
    }

    fn capabilities(&self, model: &ModelId) -> Option<Capabilities> {
        (model == &self.config.model).then(|| self.config.capabilities.clone())
    }

    async fn stream(
        &self,
        mut request: ProviderRequest,
        ctx: ProviderCallContext,
    ) -> Result<ProviderStream, ProviderError> {
        super::audio::project(&mut request, true);
        super::tool_names::validate(&request)?;
        let tool_names = super::tool_names::ToolNames::new(&request);
        // Validation and serialization are deliberately before credential
        // acquisition. Unsupported stateful/hosted overrides therefore cannot
        // trigger credential refresh or provider I/O.
        let payload = self.build_payload(&request, &ctx.session)?;
        let body = serde_json::to_vec(&payload)
            .map_err(|_| bad_request("Responses request could not be encoded"))?;
        if body.len() > MAX_REQUEST_BYTES {
            return Err(bad_request("Responses request exceeded its byte bound"));
        }
        let lease = self.acquire_credential(&ctx).await?;
        let mut headers = vec![
            ("content-type".into(), "application/json".into()),
            ("accept".into(), "text/event-stream".into()),
        ];
        if let Some(lease) = lease.as_ref() {
            headers.push((
                "authorization".into(),
                format!("Bearer {}", lease.secret().expose()),
            ));
        }
        headers.extend(self.config.extra_headers.iter().cloned());
        let http = HttpRequest {
            url: self.responses_url.clone(),
            headers,
            body,
        };
        let credential_source = self.credential_source.clone();
        let credential_target = self.credential_target.clone();
        let rejected_revision = lease.as_ref().map(|lease| lease.revision().clone());
        let clock = self.clock.clone();
        let credentials = RequestCredentials::from_request(&http);
        let post = self.transport.post_response(http);
        tokio::pin!(post);
        let response = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return Err(ProviderError::new(ProviderErrorKind::Cancelled, "cancelled"));
            }
            _ = wait_for_deadline(ctx.deadline, clock.as_ref()) => {
                return Err(ProviderError::new(ProviderErrorKind::Timeout, "provider deadline elapsed"));
            }
            result = &mut post => match result {
                Ok(response) => response,
                Err(error) if error.kind == ProviderErrorKind::Auth
                    && credential_source.is_some()
                    && rejected_revision.is_some() => {
                    let rejected = classify_auth_rejection(
                        credential_source.expect("source checked"),
                        credential_target,
                        rejected_revision.expect("revision checked"),
                        &ctx.cancel,
                        ctx.deadline,
                        clock,
                    ).await;
                    return Err(error_redaction::carry_auth_reason(rejected, &error, &credentials));
                }
                Err(error) => return Err(sanitize_transport_error(error, &credentials)),
            },
        };

        // Read before the body moves: these headers describe the credential
        // that served this attempt, and nothing downstream can recover them
        // once the stream is running.
        let rate_limits = ratelimit::snapshot_from_headers(&response.headers);
        let mut bytes = response.body;
        let cancel = ctx.cancel.clone();
        let deadline = ctx.deadline;
        let clock = self.clock.clone();
        let credential_source = self.credential_source.clone();
        let credential_target = self.credential_target.clone();
        let rejected_revision = lease.as_ref().map(|lease| lease.revision().clone());
        let terminal_output = self.config.terminal_output;
        let buffer_text = !request.hosted_tools.is_empty();
        let out = stream! {
            // Emitted first so a consumer sees the limit state that governed
            // this attempt before any of its output.
            if !rate_limits.is_empty() {
                yield ProviderStreamEvent::RateLimit { snapshot: rate_limits };
            }
            let mut parser = super::sse::SseFrameParser::new();
            let mut pending_bytes = Vec::new();
            let mut state = StreamState {
                credentials,
                terminal_output,
                buffer_text,
                ..StreamState::default()
            };
            let mut done = false;

            'outer: loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        yield ProviderStreamEvent::Error {
                            error: ProviderError::new(ProviderErrorKind::Cancelled, "Responses provider request cancelled"),
                        };
                        return;
                    }
                    _ = wait_for_deadline(deadline, clock.as_ref()) => {
                        yield ProviderStreamEvent::Error {
                            error: ProviderError::new(ProviderErrorKind::Timeout, "Responses provider deadline elapsed"),
                        };
                        return;
                    }
                    chunk = bytes.next() => chunk,
                };
                let Some(chunk) = next else { break };
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(error) if error.kind == ProviderErrorKind::Auth
                        && !state.saw_semantic_event
                        && credential_source.is_some()
                        && rejected_revision.is_some() => {
                        let rejected = classify_auth_rejection(
                            credential_source.clone().expect("source checked"),
                            credential_target.clone(),
                            rejected_revision.clone().expect("revision checked"),
                            &cancel,
                            deadline,
                            clock.clone(),
                        ).await;
                        yield ProviderStreamEvent::Error {
                            error: error_redaction::carry_auth_reason(
                                rejected,
                                &error,
                                &state.credentials,
                            ),
                        };
                        return;
                    }
                    Err(error) => {
                        yield ProviderStreamEvent::Error { error: sanitize_transport_error(error, &state.credentials) };
                        return;
                    }
                };
                let text = match push_utf8(&mut pending_bytes, &chunk) {
                    Ok(Some(text)) => text,
                    Ok(None) => continue,
                    Err(error) => {
                        yield ProviderStreamEvent::Error { error };
                        return;
                    }
                };
                parser.push_str(&text);
                if parser.buffered_len() > MAX_SSE_BUFFER_BYTES {
                    yield ProviderStreamEvent::Error {
                        error: malformed("Responses SSE frame exceeded its bound"),
                    };
                    return;
                }
                for frame in parser.drain_frames() {
                    let data = frame.data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    if data == "[DONE]" {
                        match take_terminal(
                            &mut state,
                            credential_source.clone(),
                            credential_target.clone(),
                            rejected_revision.clone(),
                            &cancel,
                            deadline,
                            clock.clone(),
                        ).await {
                            Ok(event) => yield event,
                            Err(error) => yield ProviderStreamEvent::Error { error },
                        }
                        done = true;
                        break 'outer;
                    }
                    let event = match decode_event(data, frame.event.as_deref()) {
                        Ok(event) => event,
                        Err(error) => {
                            yield ProviderStreamEvent::Error { error };
                            return;
                        }
                    };
                    let mut events = Vec::new();
                    if let Err(error) = event_to_events(event, &mut state, &mut events) {
                        yield ProviderStreamEvent::Error { error };
                        return;
                    }
                    for event in events {
                        yield event;
                    }
                }
            }

            if done {
                return;
            }
            if !pending_bytes.is_empty() {
                yield ProviderStreamEvent::Error {
                    error: malformed("Responses stream ended with incomplete UTF-8"),
                };
                return;
            }
            if let Some(frame) = parser.finish() {
                let data = frame.data.trim();
                if data == "[DONE]" {
                    match take_terminal(
                        &mut state,
                        credential_source.clone(),
                        credential_target.clone(),
                        rejected_revision.clone(),
                        &cancel,
                        deadline,
                        clock.clone(),
                    ).await {
                        Ok(event) => yield event,
                        Err(error) => yield ProviderStreamEvent::Error { error },
                    }
                    return;
                }
                if !data.is_empty() {
                    let event = match decode_event(data, frame.event.as_deref()) {
                        Ok(event) => event,
                        Err(error) => {
                            yield ProviderStreamEvent::Error { error };
                            return;
                        }
                    };
                    let mut events = Vec::new();
                    if let Err(error) = event_to_events(event, &mut state, &mut events) {
                        yield ProviderStreamEvent::Error { error };
                        return;
                    }
                    for event in events {
                        yield event;
                    }
                }
            }
            match take_terminal(
                &mut state,
                credential_source,
                credential_target,
                rejected_revision,
                &cancel,
                deadline,
                clock,
            ).await {
                Ok(event) => yield event,
                Err(error) => yield ProviderStreamEvent::Error { error },
            }
        };
        Ok(tool_names.restore_stream(Box::pin(out), false))
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn a_stream_rejection_carries_only_a_checked_provider_reason() {
        for kind in ["response.failed", "error"] {
            for (message, expected) in [
                ("Invalid\nargument", Some("Invalid argument")),
                ("Echoed responses-test-key", None),
                ("Echoed Bearer responses-test-key", None),
            ] {
                let error = json!({"code":"invalid_request_error","message":message});
                let event = if kind == "response.failed" {
                    json!({"type":kind,"response":{"error":error}})
                } else {
                    json!({"type":kind,"code":"invalid_request_error","message":message})
                };
                let frame = format!("data: {event}\n\ndata: [DONE]\n\n");
                let provider = ResponsesProvider::new(
                    ReplayTransport::new(&frame),
                    ResponsesConfig::openai("gpt-test")
                        .with_api_key(Secret::new("responses-test-key")),
                )
                .unwrap();
                let events: Vec<_> = provider
                    .stream(
                        ProviderRequest::new(ModelId::new("gpt-test"), vec![Message::user("hi")]),
                        ctx(),
                    )
                    .await
                    .unwrap()
                    .collect()
                    .await;
                let error = events
                    .iter()
                    .find_map(|event| match event {
                        ProviderStreamEvent::Error { error } => Some(error),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(error.kind, ProviderErrorKind::BadRequest);
                assert_eq!(
                    error.metadata.get("provider.detail"),
                    expected.map(Into::into).as_ref()
                );
                assert_eq!(
                    error.message,
                    expected
                        .map(|reason| format!("Responses provider rejected the request: {reason}"))
                        .unwrap_or_else(|| "Responses provider rejected the request".into())
                );
                assert!(!format!("{events:?}").contains("responses-test-key"));
            }
        }
    }
    use super::*;
    use agent_runtime_core::provider::ProviderAttemptPurpose;
    use futures_util::StreamExt;
    use std::sync::Mutex;

    use agent_runtime_core::cancel::Cancellation;
    use agent_runtime_core::content::{ToolCall, ToolResultBlock};
    use agent_runtime_core::ids::{AttemptId, RequestId};
    use agent_runtime_core::provider::{
        CacheEndpointIdentity, CacheEvidenceCapabilities, CacheIdentity, CacheIdentityFragment,
        CacheRetentionContract, ProviderCacheBehavior, ProviderCacheContract, SyntheticConformance,
    };
    use agent_runtime_registry::{Fingerprint, RegistryRevision};

    #[derive(Debug)]
    struct ReplayTransport {
        body: String,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl ReplayTransport {
        fn new(body: impl Into<String>) -> Self {
            Self {
                body: body.into(),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().expect("requests poisoned").clone()
        }
    }

    #[async_trait]
    impl HttpTransport for ReplayTransport {
        async fn post_stream(
            &self,
            request: HttpRequest,
        ) -> Result<super::super::transport::ByteStream, ProviderError> {
            self.requests
                .lock()
                .expect("requests poisoned")
                .push(request);
            let body = self.body.clone();
            let out = stream! { yield Ok(body.into_bytes()); };
            Ok(Box::pin(out))
        }
    }

    #[derive(Debug)]
    struct PendingTransport;

    #[async_trait]
    impl HttpTransport for PendingTransport {
        async fn post_stream(
            &self,
            _request: HttpRequest,
        ) -> Result<super::super::transport::ByteStream, ProviderError> {
            Ok(Box::pin(futures_util::stream::pending()))
        }
    }

    fn ctx() -> ProviderCallContext {
        ProviderCallContext {
            session: SessionId::new("session-test"),
            request_id: RequestId::new("request-test"),
            attempt_id: AttemptId::new("attempt-test"),
            cache_identity: None,
            purpose: ProviderAttemptPurpose::Ordinary,
            cancel: Cancellation::new(),
            deadline: Deadline::never(),
        }
    }

    fn provider(body: &str) -> ResponsesProvider<ReplayTransport> {
        ResponsesProvider::new(
            ReplayTransport::new(body),
            ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5"),
        )
        .expect("valid Responses config")
    }

    async fn collect_events(body: &str, request: ProviderRequest) -> Vec<ProviderStreamEvent> {
        let provider = provider(body);
        let mut stream = provider
            .stream(request, ctx())
            .await
            .expect("stream begins");
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event);
        }
        events
    }

    #[test]
    fn endpoint_and_debug_are_safe() {
        assert!(
            ResponsesProvider::new(
                ReplayTransport::new(""),
                ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5"),
            )
            .is_ok()
        );
        assert!(
            ResponsesProvider::new(
                ReplayTransport::new(""),
                ResponsesConfig::new("https://api.x.ai/v1/../unsafe", "grok-4.5"),
            )
            .is_err()
        );
        let mut config = ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5");
        config.api_key = Some(Secret::new("response-secret"));
        let provider = ResponsesProvider::new(ReplayTransport::new(""), config).unwrap();
        let rendered = format!("{provider:?}");
        assert!(!rendered.contains("response-secret"));
    }

    #[tokio::test]
    async fn request_is_stateless_and_maps_options_images_tools_and_cache() {
        let body = concat!(
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}}\n\n",
            "data: [DONE]\n\n"
        );
        let provider = provider(body);
        let mut request = ProviderRequest::new(
            ModelId::new("grok-4.5"),
            vec![
                Message::system("system"),
                Message {
                    role: Role::User,
                    content: vec![
                        ContentPart::text("look"),
                        ContentPart::Image {
                            url: "https://example.test/image.png".into(),
                            detail: Some("high".into()),
                        },
                    ],
                },
            ],
        );
        request
            .tools
            .push(agent_runtime_core::provider::ToolSchema {
                name: "read".into(),
                description: "read a file".into(),
                input_schema: json!({"type":"object","properties":{}}),
            });
        request.tool_choice = ToolChoice::Required;
        request.reasoning = Some(agent_runtime_core::provider::ReasoningConfig {
            effort: Some("ultra".into()),
            max_tokens: None,
        });
        request.max_output_tokens = Some(128);
        request.structured_output = Some(agent_runtime_core::provider::StructuredOutputConfig {
            schema: json!({"type":"object"}),
            name: Some("answer".into()),
        });
        let mut stream = provider.stream(request, ctx()).await.unwrap();
        while stream.next().await.is_some() {}
        let body: Value = serde_json::from_slice(&provider.transport().requests()[0].body).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["prompt_cache_key"], "session-test");
        assert_eq!(body["reasoning"]["effort"], "ultra");
        assert_eq!(body["max_output_tokens"], 128);
        assert_eq!(body["text"]["format"]["type"], "json_schema");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tool_choice"], "required");
        assert_eq!(body["input"][1]["content"][1]["type"], "input_image");
    }

    fn cache_identity(route: &str, prefix: &str) -> CacheIdentity {
        CacheIdentity::builder(
            "responses",
            ModelId::new("grok-4.5"),
            CacheEndpointIdentity::from_opaque("endpoint-a", RegistryRevision::new("endpoint-1")),
            RegistryRevision::new("adapter-1"),
            Fingerprint::of("profile-1"),
        )
        .provider_key(Fingerprint::of(route))
        .stable_prefix([CacheIdentityFragment::new(
            "system",
            Fingerprint::of(prefix),
        )])
        .build()
    }

    #[test]
    fn prompt_cache_key_is_a_stable_routing_partition_not_the_full_identity() {
        let provider = provider("");
        let first_identity = cache_identity("route-a", "stable-v1");
        let changed_prefix_identity = cache_identity("route-a", "stable-v2");
        let isolated_identity = cache_identity("route-b", "stable-v1");

        assert_eq!(first_identity.profile(), &Fingerprint::of("profile-1"));

        let first = provider
            .build_payload(
                &ProviderRequest::new(ModelId::new("grok-4.5"), vec![])
                    .with_cache_identity(first_identity.clone()),
                &SessionId::new("session-a"),
            )
            .expect("first payload");
        let changed_prefix = provider
            .build_payload(
                &ProviderRequest::new(ModelId::new("grok-4.5"), vec![])
                    .with_cache_identity(changed_prefix_identity.clone()),
                &SessionId::new("session-a"),
            )
            .expect("changed-prefix payload");
        let isolated = provider
            .build_payload(
                &ProviderRequest::new(ModelId::new("grok-4.5"), vec![])
                    .with_cache_identity(isolated_identity),
                &SessionId::new("session-b"),
            )
            .expect("isolated payload");

        // OpenAI combines this key with the exact prompt-prefix hash. Keeping
        // it stable across prefixes preserves routing locality; the exact
        // CacheIdentity remains attached to each request for Runtime
        // correlation and the provider's prefix match distinguishes the
        // changed prefix.
        assert_eq!(
            first["prompt_cache_key"],
            changed_prefix["prompt_cache_key"]
        );
        assert_ne!(
            first_identity.digest(),
            changed_prefix_identity.digest(),
            "the exact identity still distinguishes prompt-prefix changes"
        );
        assert_ne!(first["prompt_cache_key"], isolated["prompt_cache_key"]);
    }

    fn kept_note_requests() -> (Vec<Message>, Vec<Message>) {
        let note = || Message::system("About 2,000 input tokens remain.");
        let closing = vec![Message::user("fix the bug"), note()];
        let mut kept = closing.clone();
        kept.push(Message::assistant(vec![
            ContentPart::text("reading"),
            ContentPart::ToolCall(agent_runtime_core::content::ToolCall {
                id: agent_runtime_core::ids::ToolCallId::new("call-1"),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
            }),
        ]));
        kept.push(Message::tool_result(
            agent_runtime_core::content::ToolResultBlock {
                call_id: agent_runtime_core::ids::ToolCallId::new("call-1"),
                name: "read".into(),
                content: vec![ContentPart::text("contents")],
                is_error: false,
            },
        ));
        kept.push(Message::user("next"));
        (closing, kept)
    }

    #[test]
    fn a_kept_note_renders_the_same_item_closing_and_in_history() {
        let (closing, kept) = kept_note_requests();
        let first = translate_history(&closing).unwrap();
        let second = translate_history(&kept).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(&second[..2], &first[..]);
        assert_eq!(
            second[1]["role"], "system",
            "the note stays where it was read"
        );
        assert_eq!(second[2]["role"], "assistant");
    }

    #[test]
    fn normalized_contract_controls_key_and_drops_explicit_only_metadata() {
        let mut config = ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5");
        config.capabilities.cache_contract = Some(ProviderCacheContract {
            behavior: ProviderCacheBehavior::ExplicitBreakpoint { max_breakpoints: 4 },
            retention: CacheRetentionContract {
                minimum_retention_ms: Some(30_000),
                read_refreshes: true,
                write_refreshes: true,
            },
            key_revision: Some(RegistryRevision::new("explicit-key-1")),
            ..ProviderCacheContract::default()
        });
        let provider = ResponsesProvider::new(ReplayTransport::new(""), config)
            .expect("valid Responses config");
        let capabilities = provider
            .capabilities(&ModelId::new("grok-4.5"))
            .expect("configured model capabilities");
        assert_eq!(capabilities.prompt_cache, PromptCacheControl::Implicit);
        let contract = capabilities.cache_contract();
        assert_eq!(contract.behavior, ProviderCacheBehavior::ImplicitPrefix);
        assert_eq!(contract.key_revision, None);
        assert_eq!(contract.retention, CacheRetentionContract::default());
        assert_eq!(contract.trailing_system, TrailingSystemPlacement::InPlace);
        let payload = provider
            .build_payload(
                &ProviderRequest::new(ModelId::new("grok-4.5"), vec![]),
                &SessionId::new("session-a"),
            )
            .expect("payload");
        assert_eq!(payload["prompt_cache_key"], "session-a");
    }

    #[test]
    fn normalized_unsupported_contract_overrides_conflicting_legacy_field() {
        let mut config = ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5");
        config.capabilities.prompt_cache = PromptCacheControl::Explicit { max_breakpoints: 4 };
        config.capabilities.cache_contract = Some(ProviderCacheContract::default());
        let provider = ResponsesProvider::new(ReplayTransport::new(""), config)
            .expect("valid Responses config");
        let capabilities = provider
            .capabilities(&ModelId::new("grok-4.5"))
            .expect("configured model capabilities");
        assert_eq!(capabilities.prompt_cache, PromptCacheControl::None);
        assert_eq!(
            capabilities.cache_contract().behavior,
            ProviderCacheBehavior::Unsupported
        );
        let payload = provider
            .build_payload(
                &ProviderRequest::new(ModelId::new("grok-4.5"), vec![]),
                &SessionId::new("session-a"),
            )
            .expect("payload");
        assert!(payload.get("prompt_cache_key").is_none());
    }

    fn conformed_config(base_url: &str) -> ResponsesConfig {
        let mut config = ResponsesConfig::new(base_url, "gpt-4.1");
        config.capabilities.cache_contract = Some(ProviderCacheContract {
            behavior: ProviderCacheBehavior::ImplicitPrefix,
            evidence: CacheEvidenceCapabilities {
                stream: true,
                ..Default::default()
            },
            maintenance: [
                ProviderAttemptPurpose::CacheKeepalive,
                ProviderAttemptPurpose::CacheHandoffCheckpoint,
                ProviderAttemptPurpose::IdleCompaction,
            ]
            .into_iter()
            .collect(),
            conformance: Some(SyntheticConformance::complete()),
            ..ProviderCacheContract::default()
        });
        config
    }

    #[test]
    fn official_openai_responses_preserves_all_synthetic_conformance_gates() {
        for base_url in ["https://api.openai.com/v1", "https://api.openai.com/v1/"] {
            let provider =
                ResponsesProvider::new(ReplayTransport::new(""), conformed_config(base_url))
                    .expect("valid official Responses config");
            let capabilities = provider
                .capabilities(&ModelId::new("gpt-4.1"))
                .expect("configured model capabilities");
            let contract = capabilities.cache_contract();

            assert_eq!(capabilities.prompt_cache, PromptCacheControl::Implicit);
            assert_eq!(contract.conformance, Some(SyntheticConformance::complete()));
            for purpose in [
                ProviderAttemptPurpose::CacheKeepalive,
                ProviderAttemptPurpose::CacheHandoffCheckpoint,
                ProviderAttemptPurpose::IdleCompaction,
            ] {
                assert!(
                    contract.supports_synthetic(purpose),
                    "official endpoint should support {purpose:?}"
                );
            }
        }
    }

    #[test]
    fn non_official_responses_endpoints_clear_synthetic_conformance() {
        for base_url in [
            "https://api.x.ai/v1",
            "https://api.openai.com.evil/v1",
            "https://api.openai.com/v1/extra",
            "https://api.openai.com/v1//",
            "http://api.openai.com/v1",
        ] {
            let provider =
                ResponsesProvider::new(ReplayTransport::new(""), conformed_config(base_url))
                    .expect("valid custom Responses config");
            let capabilities = provider
                .capabilities(&ModelId::new("gpt-4.1"))
                .expect("configured model capabilities");
            let contract = capabilities.cache_contract();

            assert_eq!(capabilities.prompt_cache, PromptCacheControl::Implicit);
            assert!(
                contract.maintenance.is_empty(),
                "custom endpoint retained maintenance: {base_url}"
            );
            assert_eq!(contract.conformance, None, "custom endpoint: {base_url}");
            for purpose in [
                ProviderAttemptPurpose::CacheKeepalive,
                ProviderAttemptPurpose::CacheHandoffCheckpoint,
                ProviderAttemptPurpose::IdleCompaction,
            ] {
                assert!(
                    !contract.supports_synthetic(purpose),
                    "custom endpoint should remain observe-only for {purpose:?}: {base_url}"
                );
            }
        }
    }

    #[test]
    fn same_producer_reasoning_keeps_responses_request_bytes() {
        use crate::reasoning_history_tests::{history, producer, request};

        let provider = provider("");
        let current = producer("xai", "grok-4.5");
        let canonical = history(Some(current.clone()), true);
        let own = request(&canonical, &current, &provider);
        assert_eq!(own.messages, canonical);
        let legacy = request(&history(None, true), &current, &provider);
        let session = SessionId::new("s");
        assert_eq!(
            serde_json::to_vec(&provider.build_payload(&own, &session).unwrap()).unwrap(),
            serde_json::to_vec(&provider.build_payload(&legacy, &session).unwrap()).unwrap()
        );
    }

    #[test]
    fn foreign_reasoning_is_omitted_before_responses_validation() {
        use crate::reasoning_history_tests::{
            assert_no_foreign_reasoning, history, producer, request,
        };

        let provider = provider("");
        let current = producer("xai", "grok-4.5");
        let canonical = history(Some(producer("foreign-provider", "foreign-model")), true);
        let projected = request(&canonical, &current, &provider);
        assert_eq!(projected.messages.len(), canonical.len());
        assert!(projected.messages[2].content.is_empty());
        let body = provider
            .build_payload(&projected, &SessionId::new("s"))
            .unwrap();
        assert_no_foreign_reasoning(&body);
        assert_eq!(body["input"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn continuation_replays_reasoning_before_function_call_and_result() {
        let request = ProviderRequest::new(
            ModelId::new("grok-4.5"),
            vec![
                Message::assistant(vec![
                    ContentPart::Reasoning {
                        text: "summary".into(),
                        redacted: false,
                        signature: Some("encrypted".into()),
                        producer: None,
                    },
                    ContentPart::ToolCall(ToolCall {
                        id: agent_runtime_core::ids::ToolCallId::new("call-1"),
                        name: "read".into(),
                        arguments: json!({"path":"a"}),
                    }),
                ]),
                Message::tool_result(ToolResultBlock {
                    call_id: agent_runtime_core::ids::ToolCallId::new("call-1"),
                    name: "read".into(),
                    content: vec![ContentPart::text("contents")],
                    is_error: false,
                }),
            ],
        );
        let provider = provider(
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\ndata: [DONE]\n\n",
        );
        let body = provider
            .build_payload(&request, &SessionId::new("s"))
            .unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "reasoning");
        assert_eq!(input[0]["encrypted_content"], "encrypted");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "call-1");
    }

    #[tokio::test]
    async fn normalizes_reasoning_text_tools_usage_cache_and_completion() {
        let body = concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[]}}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"think\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}],\"encrypted_content\":\"enc\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"answer\"}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"{}\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":4},\"output_tokens\":8,\"output_tokens_details\":{\"reasoning_tokens\":3}}}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut request = ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]);
        request
            .tools
            .push(agent_runtime_core::provider::ToolSchema {
                name: "read".into(),
                description: "read".into(),
                input_schema: json!({"type":"object"}),
            });
        let events = collect_events(body, request).await;
        assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::ReasoningDelta { text, .. } if text == "think")));
        assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::ReasoningDelta { signature: Some(signature), .. } if signature == "enc")));
        assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::ToolCallDelta { id: Some(id), .. } if id == "call_1")));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderStreamEvent::CacheObservation {
                read_tokens: Some(4),
                write_tokens: None,
            }
        )));
        assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::Usage { delta } if delta.get(CounterKind::InputUncached) == 6 && delta.get(CounterKind::InputCached) == 4 && delta.get(CounterKind::Output) == 5 && delta.get(CounterKind::Reasoning) == 3)));
        assert!(matches!(
            events.last(),
            Some(ProviderStreamEvent::Finish {
                reason: FinishReason::ToolCalls
            })
        ));
    }

    #[tokio::test]
    async fn keeps_first_reasoning_signature_when_terminal_output_reencrypts_it() {
        // The ChatGPT/Codex backend re-encrypts `encrypted_content` on every
        // serialization, so the reasoning item inside `response.completed`
        // carries different bytes than the streamed `output_item.done`.
        let body = concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[]}}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"think\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}],\"encrypted_content\":\"enc-a\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"answer\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}],\"encrypted_content\":\"enc-b\"},{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"answer\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":8}}}\n\n",
            "data: [DONE]\n\n"
        );
        let request = ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]);
        let events = collect_events(body, request).await;
        let signatures: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                ProviderStreamEvent::ReasoningDelta {
                    signature: Some(signature),
                    ..
                } => Some(signature.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(signatures, ["enc-a"]);
        assert!(matches!(
            events.last(),
            Some(ProviderStreamEvent::Finish {
                reason: FinishReason::Stop
            })
        ));
    }

    #[test]
    fn chatgpt_preset_targets_codex_backend_with_usage_only_terminal() {
        let config = ResponsesConfig::chatgpt("gpt-5.3").with_chatgpt_account("acct-1");
        assert_eq!(config.base_url, CHATGPT_CODEX_BASE_URL);
        assert_eq!(config.capabilities.auth, AuthKind::Bearer);
        assert_eq!(config.terminal_output, TerminalOutputPolicy::UsageOnly);
        let headers: Vec<(&str, &str)> = config
            .extra_headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            headers,
            [
                ("OpenAI-Beta", "responses=experimental"),
                ("originator", "codex_cli_rs"),
                ("chatgpt-account-id", "acct-1"),
            ]
        );
    }

    #[tokio::test]
    async fn usage_only_terminal_ignores_reserialized_output() {
        // The Codex backend's terminal payload re-serializes every item:
        // reasoning is re-encrypted, summaries can be re-ordered, and hosted
        // items may appear. Under `UsageOnly` none of that is reconciled —
        // streamed items stand, and the terminal payload contributes usage.
        let body = concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[]}}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"think\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}],\"encrypted_content\":\"enc-a\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"answer\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"reordered\"}],\"encrypted_content\":\"enc-b\"},{\"type\":\"web_search_call\",\"id\":\"ws_1\"}],\"usage\":{\"input_tokens\":10,\"output_tokens\":8}}}\n\n",
            "data: [DONE]\n\n"
        );
        let provider = ResponsesProvider::new(
            ReplayTransport::new(body),
            ResponsesConfig::chatgpt("gpt-5.3"),
        )
        .expect("valid ChatGPT config");
        let request = ProviderRequest::new(ModelId::new("gpt-5.3"), vec![Message::user("hi")]);
        let mut stream = provider
            .stream(request, ctx())
            .await
            .expect("stream begins");
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event);
        }
        assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::ReasoningDelta { signature: Some(signature), .. } if signature == "enc-a")));
        assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::Usage { delta } if delta.get(CounterKind::Output) > 0)));
        assert!(matches!(
            events.last(),
            Some(ProviderStreamEvent::Finish {
                reason: FinishReason::Stop
            })
        ));
    }

    #[tokio::test]
    async fn cache_observation_preserves_zero_write_and_omission_independently() {
        let cases = [
            (
                "zero-read",
                "{\"input_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens\":2}",
                Some(0),
                None,
                0,
                0,
            ),
            (
                "omitted",
                "{\"input_tokens\":10,\"output_tokens\":2}",
                None,
                None,
                0,
                0,
            ),
            (
                "write-only",
                "{\"input_tokens\":10,\"input_tokens_details\":{\"cache_write_tokens\":3},\"output_tokens\":2}",
                None,
                Some(3),
                0,
                3,
            ),
        ];

        for (name, usage, expected_read, expected_write, cached, written) in cases {
            let body = format!(
                "data: {{\"type\":\"response.completed\",\"response\":{{\"output\":[],\"usage\":{usage}}}}}\n\ndata: [DONE]\n\n"
            );
            let events = collect_events(
                body.as_str(),
                ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]),
            )
            .await;
            let observations: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    ProviderStreamEvent::CacheObservation {
                        read_tokens,
                        write_tokens,
                    } => Some((*read_tokens, *write_tokens)),
                    _ => None,
                })
                .collect();

            if expected_read.is_none() && expected_write.is_none() {
                assert!(observations.is_empty(), "{name} must stay absent");
            } else {
                assert_eq!(
                    observations,
                    vec![(expected_read, expected_write)],
                    "{name}"
                );
            }
            let usage = events.iter().find_map(|event| match event {
                ProviderStreamEvent::Usage { delta } => Some(delta),
                _ => None,
            });
            let usage = usage.expect("usage event");
            assert_eq!(usage.get(CounterKind::InputCached), cached, "{name}");
            assert_eq!(usage.get(CounterKind::CacheWrite), written, "{name}");
        }
    }

    #[tokio::test]
    async fn frames_after_the_first_terminal_are_ignored_not_conflicting() {
        // The ChatGPT Codex backend keeps sending frames after the terminal
        // event. The attempt ends at the first terminal; nothing after it is
        // committed and the trailing frames are not a malformed stream.
        let body = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"trailing\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":9}}}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"}}}\n\n",
            "data: [DONE]\n\n"
        );
        let provider = ResponsesProvider::new(
            ReplayTransport::new(body),
            ResponsesConfig::chatgpt("gpt-5.3"),
        )
        .expect("valid ChatGPT config");
        let request = ProviderRequest::new(ModelId::new("gpt-5.3"), vec![Message::user("hi")]);
        let mut stream = provider
            .stream(request, ctx())
            .await
            .expect("stream begins");
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event);
        }
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                ProviderStreamEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            text, "answer",
            "nothing after the first terminal is committed"
        );
        let output_usage: u64 = events
            .iter()
            .filter_map(|event| match event {
                ProviderStreamEvent::Usage { delta } => Some(delta.get(CounterKind::Output)),
                _ => None,
            })
            .sum();
        assert_eq!(output_usage, 1, "trailing terminal usage is not committed");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderStreamEvent::Error { .. })),
            "{events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(ProviderStreamEvent::Finish {
                reason: FinishReason::Stop
            })
        ));

        // A failed attempt keeps its first classification even when the
        // backend follows `response.failed` with a generic `error` frame.
        let failed_then_error = concat!(
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\"}}}\n\n",
            "data: {\"type\":\"error\",\"code\":\"server_error\"}\n\n",
            "data: [DONE]\n\n"
        );
        let events = collect_events(
            failed_then_error,
            ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]),
        )
        .await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(
            matches!(events.last(), Some(ProviderStreamEvent::Error { error }) if error.kind == ProviderErrorKind::RateLimited),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn incomplete_and_malformed_streams_are_terminal_and_structured() {
        let incomplete = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
            "data: [DONE]\n\n"
        );
        let events = collect_events(
            incomplete,
            ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]),
        )
        .await;
        assert!(matches!(
            events.last(),
            Some(ProviderStreamEvent::Finish {
                reason: FinishReason::Length
            })
        ));

        let missing_terminal =
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
        let events = collect_events(
            missing_terminal,
            ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]),
        )
        .await;
        assert!(
            matches!(events.last(), Some(ProviderStreamEvent::Error { error }) if error.kind == ProviderErrorKind::MalformedStream)
        );
    }

    #[tokio::test]
    async fn unsupported_state_is_rejected_before_credential_or_transport_io() {
        let transport = ReplayTransport::new("");
        let mut config = ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5");
        config.api_key = Some(Secret::new("secret"));
        let provider = ResponsesProvider::new(transport, config).unwrap();
        let mut request = ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]);
        request.vendor_extensions = json!({"previous_response_id":"resp_1"});
        let error = match provider.stream(request, ctx()).await {
            Ok(_) => panic!("unsupported state unexpectedly started"),
            Err(error) => error,
        };
        assert_eq!(error.kind, ProviderErrorKind::Unsupported);
        assert!(provider.transport().requests().is_empty());
    }

    #[tokio::test]
    async fn invalid_reasoning_effort_is_rejected_before_transport_io() {
        for effort in [" ".to_owned(), "x".repeat(MAX_REASONING_EFFORT_CHARS + 1)] {
            let transport = ReplayTransport::new("");
            let mut config = ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5");
            config.api_key = Some(Secret::new("secret"));
            let provider = ResponsesProvider::new(transport, config).unwrap();
            let mut request =
                ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]);
            request.reasoning = Some(agent_runtime_core::provider::ReasoningConfig {
                effort: Some(effort),
                max_tokens: None,
            });

            let error = match provider.stream(request, ctx()).await {
                Ok(_) => panic!("invalid reasoning effort unexpectedly started"),
                Err(error) => error,
            };
            assert_eq!(error.kind, ProviderErrorKind::BadRequest);
            assert!(provider.transport().requests().is_empty());
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_idle_stream() {
        let provider = ResponsesProvider::new(
            PendingTransport,
            ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5"),
        )
        .unwrap();
        let cancel = Cancellation::new();
        let ctx = ProviderCallContext {
            session: SessionId::new("s"),
            request_id: RequestId::new("r"),
            attempt_id: AttemptId::new("a"),
            cache_identity: None,
            purpose: ProviderAttemptPurpose::Ordinary,
            cancel: cancel.clone(),
            deadline: Deadline::never(),
        };
        let request = ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("hi")]);
        let mut stream = provider.stream(request, ctx).await.unwrap();
        cancel.cancel(agent_runtime_core::cancel::CancelReason::UserRequested);
        assert!(
            matches!(stream.next().await, Some(ProviderStreamEvent::Error { error }) if error.kind == ProviderErrorKind::Cancelled)
        );
    }

    #[test]
    fn explicit_prompt_cache_is_normalized_to_implicit_until_wire_support_is_gated() {
        let provider = ResponsesProvider::new(
            ReplayTransport::new(""),
            ResponsesConfig::new("https://api.x.ai/v1", "grok-4.5")
                .with_prompt_cache(PromptCacheControl::Explicit { max_breakpoints: 4 }),
        )
        .expect("valid Responses config");
        let capabilities = provider
            .capabilities(&ModelId::new("grok-4.5"))
            .expect("configured model capabilities");
        assert_eq!(capabilities.prompt_cache, PromptCacheControl::Implicit);
        assert_eq!(
            capabilities.cache_contract().behavior,
            ProviderCacheBehavior::ImplicitPrefix
        );
    }

    #[test]
    fn responses_config_preset_and_builders() {
        let cfg = ResponsesConfig::xai("grok-4.5")
            .with_api_key(Secret::new("test-key"))
            .with_extra_header("X-Custom", "value");

        assert_eq!(cfg.base_url, "https://api.x.ai/v1");
        assert_eq!(cfg.model.as_str(), "grok-4.5");
        assert_eq!(cfg.api_key.as_ref().map(|s| s.expose()), Some("test-key"));
        assert!(
            cfg.extra_headers
                .contains(&("X-Custom".to_string(), "value".to_string()))
        );
    }
    #[test]
    fn hosted_search_declaration_is_optional_and_has_no_cap_on_the_wire() {
        use agent_runtime_core::provider::HostedTool;
        let provider = provider("");
        let request = ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("search")]);
        let plain = provider
            .build_payload(&request, &SessionId::new("s"))
            .unwrap();
        assert!(plain.get("tools").is_none());
        let request = request.with_hosted_tools(vec![HostedTool::WebSearch { max_uses: Some(5) }]);
        let payload = provider
            .build_payload(&request, &SessionId::new("s"))
            .unwrap();
        assert_eq!(payload["tools"], json!([{"type":"web_search"}]));
        assert!(
            payload["include"]
                .as_array()
                .unwrap()
                .contains(&json!("web_search_call.action.sources"))
        );
        assert!(
            provider
                .capabilities(&request.model)
                .unwrap()
                .hosted_web_search
        );
    }

    #[tokio::test]
    async fn hosted_search_stream_normalizes_page_actions_and_query_lists() {
        let url = "https://blog.rust-lang.org/releases/";
        for (action, expected_action, expected_query) in [
            (
                json!({"type":"open_page","url":url}),
                Some(HostedSearchAction::OpenPage {
                    url: Some(url.into()),
                }),
                None,
            ),
            (
                json!({"type":"open_page","url":null}),
                Some(HostedSearchAction::OpenPage { url: None }),
                None,
            ),
            (
                json!({"type":"find_in_page","url":url,"pattern":"Rust"}),
                Some(HostedSearchAction::FindInPage {
                    url: Some(url.into()),
                    pattern: Some("Rust".into()),
                }),
                None,
            ),
            (
                json!({"type":"find","url":url,"pattern":"Rust"}),
                Some(HostedSearchAction::FindInPage {
                    url: Some(url.into()),
                    pattern: Some("Rust".into()),
                }),
                None,
            ),
            (
                json!({"type":"search","queries":["a","b"]}),
                None,
                Some("a; b"),
            ),
            (
                json!({"type":"search","query":"","queries":["", "a", "", "b"]}),
                None,
                Some("a; b"),
            ),
            (
                json!({"type":"search","query":"single","queries":["a","b"]}),
                None,
                Some("single"),
            ),
            (json!({"queries":["a","b"]}), None, Some("a; b")),
            (
                json!({"type":"unknown","queries":["a","b"]}),
                None,
                Some("a; b"),
            ),
            (json!({"type":"search","queries":[""]}), None, None),
        ] {
            let search = json!({"type":"web_search_call","id":"hosted-call","action":action});
            let frames = [
                json!({"type":"response.output_item.added","output_index":0,"item":search}),
                json!({"type":"response.output_item.done","output_index":0,"item":search}),
                json!({"type":"response.completed","response":{"output":[search],"usage":{"input_tokens":2,"output_tokens":3}}}),
            ];
            let body = frames
                .iter()
                .map(|frame| format!("data: {frame}\n\n"))
                .collect::<String>()
                + "data: [DONE]\n\n";
            let request =
                ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("search")]);
            let events = collect_events(&body, request).await;
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderStreamEvent::Error { .. })),
                "{events:?}"
            );
            let searches: Vec<_> = events
                .iter()
                .filter(|event| matches!(event, ProviderStreamEvent::HostedSearch { .. }))
                .collect();
            assert_eq!(
                searches,
                vec![&ProviderStreamEvent::HostedSearch {
                    action: expected_action,
                    query: expected_query.map(str::to_owned),
                    sources: Vec::new(),
                }]
            );
            let mut usage = UsageDelta::new();
            for event in &events {
                if let ProviderStreamEvent::Usage { delta } = event {
                    usage.merge(delta);
                }
            }
            assert_eq!(usage.get(CounterKind::WebSearchRequests), 1);
        }
    }

    #[tokio::test]
    async fn hosted_search_stream_keeps_public_sources_citations_and_usage_only() {
        use agent_runtime_core::provider::HostedTool;
        for reported in [None, Some(7), Some(0)] {
            let search = json!({"type":"web_search_call","id":"opaque-call-canary","encrypted_content":"opaque-canary","action":{"query":"rust docs","sources":[{"url":"https://rust.test","title":"Rust"}]}});
            let message = json!({"type":"message","content":[
                {"type":"output_text","text":"Rust works.","annotations":[{"type":"url_citation","start_index":0,"end_index":4,"title":"Rust","url":"https://rust.test"},{"type":"url_citation","start_index":5,"end_index":10,"title":"Rust","url":"https://rust.test"}]},
                {"type":"output_text","text":"More.","annotations":[{"type":"url_citation","start_index":0,"end_index":4,"url":"https://rust.test"}]}
            ]});
            let mut usage = json!({"input_tokens":2,"output_tokens":3});
            if let Some(count) = reported {
                usage["server_side_tool_usage_details"] = json!({"web_search_calls":count});
            }
            let frames = [
                json!({"type":"response.output_item.added","output_index":0,"item":search}),
                json!({"type":"response.output_item.done","output_index":0,"item":search}),
                json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"Rust works."}),
                json!({"type":"response.output_text.done","output_index":1,"content_index":0,"text":"Rust works."}),
                json!({"type":"response.output_text.delta","output_index":1,"content_index":1,"delta":"More."}),
                json!({"type":"response.output_text.done","output_index":1,"content_index":1,"text":"More."}),
                json!({"type":"response.output_item.done","output_index":1,"item":message}),
                json!({"type":"response.completed","response":{"output":[search,message],"usage":usage}}),
            ];
            let body = frames
                .iter()
                .map(|frame| format!("data: {frame}\n\n"))
                .collect::<String>()
                + "data: [DONE]\n\n";
            let request =
                ProviderRequest::new(ModelId::new("grok-4.5"), vec![Message::user("search")])
                    .with_hosted_tools(vec![HostedTool::WebSearch { max_uses: None }]);
            let events = collect_events(&body, request).await;
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderStreamEvent::Error { .. })),
                "{events:?}"
            );
            let searches: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    ProviderStreamEvent::HostedSearch {
                        action: None,
                        query,
                        sources,
                    } => Some((query, sources)),
                    _ => None,
                })
                .collect();
            assert_eq!(searches.len(), 1);
            assert_eq!(searches[0].0.as_deref(), Some("rust docs"));
            assert_eq!(searches[0].1[0].url, "https://rust.test");
            let text: String = events
                .iter()
                .filter_map(|event| match event {
                    ProviderStreamEvent::TextDelta { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            // A source already linked in this message is not linked again.
            assert_eq!(text, "Rust [Rust](https://rust.test) works.More.");
            let mut usage = UsageDelta::new();
            for event in &events {
                if let ProviderStreamEvent::Usage { delta } = event {
                    usage.merge(delta);
                }
            }
            assert_eq!(
                usage.get(CounterKind::WebSearchRequests),
                reported.unwrap_or(1)
            );
            assert_eq!(usage.total(), 5);
            assert!(
                !serde_json::to_string(&events)
                    .unwrap()
                    .contains("opaque-canary")
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderStreamEvent::ToolCallDelta { .. }))
            );
        }
    }
}
