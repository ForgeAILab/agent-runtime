//! A configurable OpenAI-compatible provider adapter.
//!
//! Request-building and SSE normalization are adapted from Nyx
//! `crates/nyx-provider/src/openai.rs` (donor revision in `PROVENANCE.md`),
//! with the Nyx product coupling removed: no hardcoded catalog, no `nyx-security`
//! secret type, no assistant JSON-block round-trip convention. The adapter maps
//! OpenAI Chat-Completions streaming chunks onto the neutral
//! [`ProviderStreamEvent`] vocabulary and talks to the network only through the
//! injected [`HttpTransport`], so it is fully offline-testable.

use std::fmt;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_stream::stream;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};

use agent_runtime_core::cancel::Cancellation;
use agent_runtime_core::clock::{Clock, Deadline, SystemClock};
use agent_runtime_core::content::{ContentPart, Message, Role};
use agent_runtime_core::ids::SessionId;
use agent_runtime_core::provider::{
    AuthKind, Capabilities, FinishReason, ModelDescriptor, ModelId, PromptCacheControl, Provider,
    ProviderCacheBehavior, ProviderCacheContract, ProviderCallContext, ProviderError,
    ProviderErrorKind, ProviderRequest, ProviderStream, ProviderStreamEvent, ReasoningConfig,
    ToolChoice, TrailingSystemPlacement,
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

/// Default validity requested from renewable credentials before provider I/O.
pub const DEFAULT_CREDENTIAL_MINIMUM_VALIDITY_MS: u64 = 30_000;

/// Configuration for an [`OpenAiProvider`].
pub struct OpenAiConfig {
    /// The API base URL (e.g. `https://api.openai.com/v1`).
    pub base_url: String,
    /// The model served by this adapter.
    pub model: ModelId,
    /// The model's capabilities.
    pub capabilities: Capabilities,
    /// The API key, sent as a bearer token when present.
    pub api_key: Option<Secret>,
    /// Additional headers to send with every request.
    pub extra_headers: Vec<(String, String)>,
    /// Whether to return the endpoint's `reasoning_content` from earlier
    /// turns. On by default.
    pub prior_reasoning: bool,
}

impl fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names = self
            .extra_headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        f.debug_struct("OpenAiConfig")
            .field(
                "base_url",
                &super::error_redaction::url_for_debug(&self.base_url),
            )
            .field("model", &self.model)
            .field("capabilities", &self.capabilities)
            .field("api_key_configured", &self.api_key.is_some())
            .field("extra_header_names", &header_names)
            .field("prior_reasoning", &self.prior_reasoning)
            .finish()
    }
}

impl OpenAiConfig {
    /// A config for `model` at `base_url` with basic streaming capabilities.
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: ModelId::new(model),
            capabilities: Capabilities {
                // OpenAI matches a repeated prefix on its own; the adapter's
                // only job is to keep it byte-identical and keyed.
                cache: true,
                prompt_cache: PromptCacheControl::Implicit,
                ..Capabilities::basic_streaming()
            },
            api_key: None,
            extra_headers: Vec::new(),
            prior_reasoning: true,
        }
    }

    /// Stops returning `reasoning_content` from earlier turns, for an endpoint
    /// that rejects it. The active turn's is still returned.
    pub fn without_prior_reasoning(mut self) -> Self {
        self.prior_reasoning = false;
        self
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
    /// This generic adapter currently emits only OpenAI's implicit routing
    /// key. Explicit breakpoint/resource declarations are normalized to
    /// `ImplicitPrefix` when the provider is constructed until a
    /// model-gated wire implementation is added.
    pub fn with_prompt_cache(mut self, cache: PromptCacheControl) -> Self {
        self.capabilities.override_prompt_cache(cache);
        self
    }

    /// Preset config for OpenAI (`https://api.openai.com/v1`).
    pub fn openai(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::OPENAI.base_url, model)
    }

    /// Preset config for OpenRouter (`https://openrouter.ai/api/v1`).
    pub fn openrouter(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::OPENROUTER.base_url, model)
            .with_extra_header("HTTP-Referer", "https://opencode.ai/")
            .with_extra_header("X-Title", "opencode")
    }

    /// Preset config for Groq (`https://api.groq.com/openai/v1`).
    pub fn groq(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::GROQ.base_url, model)
    }

    /// Preset config for DeepSeek (`https://api.deepseek.com/v1`).
    pub fn deepseek(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::DEEPSEEK.base_url, model)
    }

    /// Preset config for DeepInfra (`https://api.deepinfra.com/v1/openai`).
    pub fn deepinfra(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::DEEPINFRA.base_url, model)
    }

    /// Preset config for Together AI (`https://api.together.xyz/v1`).
    pub fn togetherai(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::TOGETHER.base_url, model)
    }

    /// Preset config for Fireworks AI (`https://api.fireworks.ai/inference/v1`).
    pub fn fireworks(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::FIREWORKS.base_url, model)
    }

    /// Preset config for Cerebras (`https://api.cerebras.ai/v1`).
    pub fn cerebras(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::CEREBRAS.base_url, model)
            .with_extra_header("X-Cerebras-3rd-Party-Integration", "opencode")
    }

    /// Preset config for Perplexity (`https://api.perplexity.ai`).
    pub fn perplexity(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::PERPLEXITY.base_url, model)
    }

    /// Preset config for Mistral AI (`https://api.mistral.ai/v1`).
    pub fn mistral(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::MISTRAL.base_url, model)
    }

    /// Preset config for Baseten (`https://inference.baseten.co/v1`).
    pub fn baseten(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::BASETEN.base_url, model)
    }

    /// Preset config for Nvidia NIM (`https://integrate.api.nvidia.com/v1`).
    pub fn nvidia(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::NVIDIA.base_url, model)
            .with_extra_header("X-BILLING-INVOKE-ORIGIN", "OpenCode")
    }

    /// Preset config for Kilo AI (`https://api.kilo.ai/api/gateway`).
    pub fn kilo(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::KILO.base_url, model)
            .with_extra_header("HTTP-Referer", "https://opencode.ai/")
            .with_extra_header("X-Title", "opencode")
    }

    /// Preset config for ZenMux (`https://zenmux.ai/api/v1`).
    pub fn zenmux(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::ZENMUX.base_url, model)
            .with_extra_header("HTTP-Referer", "https://opencode.ai/")
            .with_extra_header("X-Title", "opencode")
    }

    /// Preset config for LLM Gateway (`https://api.llmgateway.io/v1`).
    pub fn llmgateway(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::LLM_GATEWAY.base_url, model)
            .with_extra_header("HTTP-Referer", "https://opencode.ai/")
            .with_extra_header("X-Title", "opencode")
            .with_extra_header("X-Source", "opencode")
    }

    /// Preset config for Cloudflare AI Gateway.
    pub fn cloudflare_ai_gateway(
        account_id: impl AsRef<str>,
        gateway_id: impl AsRef<str>,
        model: impl Into<String>,
    ) -> Self {
        let template = crate::vendors::CLOUDFLARE_AI_GATEWAY.base_url;
        let (prefix, rest) = template
            .split_once("{account_id}")
            .expect("account placeholder");
        let (middle, suffix) = rest
            .split_once("{gateway_id}")
            .expect("gateway placeholder");
        Self::new(
            format!(
                "{prefix}{}{middle}{}{suffix}",
                account_id.as_ref(),
                gateway_id.as_ref()
            ),
            model,
        )
    }

    /// Preset config for Cloudflare Workers AI.
    pub fn cloudflare_workers_ai(account_id: impl AsRef<str>, model: impl Into<String>) -> Self {
        let url = crate::vendors::CLOUDFLARE_WORKERS_AI
            .base_url
            .replace("{account_id}", account_id.as_ref());
        Self::new(url, model)
    }

    /// Preset config for Azure OpenAI (`https://{resource_name}.openai.azure.com/openai/v1`).
    pub fn azure(resource_name: impl AsRef<str>, model: impl Into<String>) -> Self {
        let url = crate::vendors::AZURE
            .base_url
            .replace("{resource_name}", resource_name.as_ref().trim());
        Self::new(url, model)
    }

    /// Preset config for the Z.AI GLM API.
    pub fn zai(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::ZAI.base_url, model)
    }

    /// Preset config for a local OpenAI-compatible server on port 11434.
    pub fn local(model: impl Into<String>) -> Self {
        let mut config = Self::new(crate::vendors::LOCAL.base_url, model);
        config.capabilities.auth = AuthKind::None;
        config
    }
}

/// A provider over the OpenAI Chat-Completions streaming API.
pub struct OpenAiProvider<T: HttpTransport> {
    transport: T,
    config: OpenAiConfig,
    credential_source: Option<Arc<dyn ProviderCredentialSource>>,
    credential_target: ProviderCredentialTarget,
    credential_minimum_validity_ms: u64,
    clock: Arc<dyn Clock>,
}

impl<T: HttpTransport> fmt::Debug for OpenAiProvider<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("config", &self.config)
            .field("credential_configured", &self.credential_source.is_some())
            .field(
                "credential_minimum_validity_ms",
                &self.credential_minimum_validity_ms,
            )
            .finish_non_exhaustive()
    }
}

impl<T: HttpTransport> OpenAiProvider<T> {
    /// Builds an adapter over `transport` with `config`.
    ///
    /// A configured static API key is adapted to a non-expiring credential
    /// source so static and renewable authorization share one attempt path.
    pub fn new(transport: T, mut config: OpenAiConfig) -> Self {
        normalize_cache_capabilities(&mut config.capabilities);
        let credential_source = config.api_key.take().map(|secret| {
            Arc::new(StaticProviderCredentialSource::new(secret))
                as Arc<dyn ProviderCredentialSource>
        });
        Self {
            transport,
            config,
            credential_source,
            credential_target: ProviderCredentialTarget::new("openai-compatible")
                .expect("static provider credential target is valid"),
            credential_minimum_validity_ms: DEFAULT_CREDENTIAL_MINIMUM_VALIDITY_MS,
            clock: Arc::new(SystemClock),
        }
    }

    /// Builds an adapter using a host-injected renewable credential source.
    ///
    /// Supplying both `config.api_key` and `credential_source` is rejected
    /// before either credential or provider I/O.
    pub fn with_credential_source(
        transport: T,
        mut config: OpenAiConfig,
        credential_target: ProviderCredentialTarget,
        credential_source: Arc<dyn ProviderCredentialSource>,
    ) -> Result<Self, ProviderError> {
        normalize_cache_capabilities(&mut config.capabilities);
        if config.api_key.is_some() {
            return Err(ProviderError::new(
                ProviderErrorKind::BadRequest,
                "conflicting provider credential configuration",
            ));
        }
        Ok(Self {
            transport,
            config,
            credential_source: Some(credential_source),
            credential_target,
            credential_minimum_validity_ms: DEFAULT_CREDENTIAL_MINIMUM_VALIDITY_MS,
            clock: Arc::new(SystemClock),
        })
    }

    /// Overrides the clock used for lease validity and deadline enforcement.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Overrides the minimum remaining credential validity requested per
    /// provider attempt.
    pub fn with_credential_minimum_validity_ms(mut self, minimum_validity_ms: u64) -> Self {
        self.credential_minimum_validity_ms = minimum_validity_ms;
        self
    }

    /// The underlying transport, for tests that inspect recorded requests.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Serializes the request, keying the provider's routing partition to the
    /// exact plan's redaction-safe routing key when the adapter declares it
    /// drives one. OpenAI combines this value with the exact prompt-prefix
    /// hash; it is deliberately not the full CacheIdentity digest because a
    /// stable-history append must keep the same routing locality.
    ///
    /// The key matters more than it looks: OpenAI partitions its prefix cache
    /// by this value, so leaving it unset scatters a single conversation's
    /// turns across partitions and forfeits the reuse the stable prefix exists
    /// to earn. Keying by request id would be just as bad — it changes every
    /// turn.
    fn build_payload(&self, request: &ProviderRequest, session: &SessionId) -> Value {
        let tool_names = super::tool_names::ToolNames::new(request);
        let wire_request = tool_names.project(request);
        let request = wire_request.as_ref();
        let mut messages = Vec::new();
        let mut tool_images = Vec::new();
        for msg in &request.messages {
            if msg.role != Role::Tool && !tool_images.is_empty() {
                messages.push(json!({
                    "role": "user",
                    "content": std::mem::take(&mut tool_images),
                }));
            }
            messages.extend(to_openai_messages(msg));
            if msg.role == Role::Tool {
                tool_images.extend(tool_result_images(msg));
            }
        }
        if !tool_images.is_empty() {
            messages.push(json!({"role": "user", "content": tool_images}));
        }
        let mut payload = json!({
            "model": self.config.model.as_str(),
            "stream": true,
            "stream_options": { "include_usage": true },
            "messages": messages,
        });
        let obj = payload.as_object_mut().expect("payload is an object");
        if self
            .config
            .capabilities
            .cache_contract()
            .behavior
            .supports_stable_prefix()
        {
            let cache_key = request
                .cache_identity
                .as_ref()
                .map(|identity| identity.wire_cache_key().as_str())
                .unwrap_or_else(|| session.as_str());
            obj.insert(
                "prompt_cache_key".into(),
                Value::String(cache_key.to_owned()),
            );
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            obj.insert("tools".into(), Value::Array(tools));
        }
        if !request.tools.is_empty() || request.tool_choice != ToolChoice::Auto {
            let choice = match &request.tool_choice {
                ToolChoice::Auto => json!("auto"),
                ToolChoice::None => json!("none"),
                ToolChoice::Required => json!("required"),
                ToolChoice::Named(name) => json!({
                    "type": "function",
                    "function": { "name": name },
                }),
            };
            obj.insert("tool_choice".into(), choice);
        }
        if let Some(temp) = request.sampling.temperature {
            obj.insert("temperature".into(), json!(temp));
        }
        if let Some(top_p) = request.sampling.top_p {
            obj.insert("top_p".into(), json!(top_p));
        }
        if let Some(max) = request.max_output_tokens {
            obj.insert("max_tokens".into(), json!(max));
        }
        if let Some(effort) = request.reasoning.as_ref().map(reasoning_effort) {
            obj.insert("reasoning_effort".into(), json!(effort));
        }
        if !request.stop.is_empty() {
            obj.insert("stop".into(), json!(request.stop));
        }
        if let Some(structured) = &request.structured_output {
            obj.insert(
                "response_format".into(),
                json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": structured.name.as_deref().unwrap_or("response"),
                        "schema": structured.schema,
                        "strict": true,
                    },
                }),
            );
        }
        if let Value::Object(extensions) = &request.vendor_extensions {
            for (key, value) in extensions {
                // Normalized fields own their wire semantics. Extensions add
                // endpoint-specific options but cannot replace those fields.
                obj.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        payload
    }

    fn chat_completions_url(&self) -> Result<String, ProviderError> {
        let base = self.config.base_url.trim_end_matches('/');
        let authority_and_path = base
            .strip_prefix("https://")
            .or_else(|| base.strip_prefix("http://"))
            .ok_or_else(|| {
                ProviderError::new(ProviderErrorKind::BadRequest, "invalid provider base URL")
            })?;
        let authority = authority_and_path.split('/').next().unwrap_or_default();
        if authority.is_empty()
            || authority.contains('@')
            || base.contains(char::is_whitespace)
            || base.contains('?')
            || base.contains('#')
        {
            return Err(ProviderError::new(
                ProviderErrorKind::BadRequest,
                "invalid provider base URL",
            ));
        }
        Ok(format!("{base}/chat/completions"))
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

/// OpenAI-compatible adapters currently implement the implicit routing-key
/// contract only. Explicit breakpoint fields are model- and endpoint-scoped
/// (for example, GPT-5.6's newer wire mode) and are deliberately not emitted
/// by this generic adapter. Normalize an explicit declaration to implicit so
/// Runtime cannot plan explicit-breakpoint or synthetic behavior against a
/// wire shape this adapter does not support.
fn normalize_cache_capabilities(capabilities: &mut Capabilities) {
    capabilities.hosted_web_search = false;
    // This generic adapter emits only an implicit routing key.  Normalize all
    // declarations through that one wire shape so an explicit/resource
    // contract cannot smuggle unsupported retention, key, maintenance, or
    // resource claims into Runtime's cache projection.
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
    // `to_openai_messages` renders every system message where it stands.
    contract.trailing_system = TrailingSystemPlacement::InPlace;
    contract.maintenance.clear();
    contract.resource_operations.clear();
    contract.conformance = None;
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
    error: ProviderError,
    source: Option<Arc<dyn ProviderCredentialSource>>,
    target: ProviderCredentialTarget,
    rejected_revision: Option<ProviderCredentialRevision>,
    cancel: &Cancellation,
    deadline: Deadline,
    clock: Arc<dyn Clock>,
) -> ProviderError {
    if error.kind != ProviderErrorKind::Auth {
        return error;
    }
    // `error` is already sanitized, so its message and metadata hold only
    // the fixed class text and a checked reason; keep them.
    let rejected = || {
        let mut rejected = ProviderError::new(ProviderErrorKind::Auth, error.message.clone());
        rejected.metadata = error.metadata.clone();
        rejected
    };
    let (Some(source), Some(rejected_revision)) = (source, rejected_revision) else {
        return rejected();
    };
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
    let error = rejected();
    if outcome == CredentialInvalidation::ReplacementPossible {
        error.with_credential_recovery(ProviderCredentialRecovery::RetryWithRenewedCredential)
    } else {
        error
    }
}

fn push_utf8(pending_bytes: &mut Vec<u8>, chunk: &[u8]) -> Result<Option<String>, ProviderError> {
    pending_bytes.extend_from_slice(chunk);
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
                .expect("valid UTF-8 prefix")
                .to_owned();
            pending_bytes.drain(..valid);
            Ok(Some(text))
        }
        Err(_) => Err(ProviderError::new(
            ProviderErrorKind::MalformedStream,
            "OpenAI stream contained invalid UTF-8",
        )),
    }
}

/// Maps a reasoning config to an OpenAI `reasoning_effort` bucket, adapted from
/// the donor's `thinking_tokens` → effort mapping.
fn reasoning_effort(cfg: &ReasoningConfig) -> String {
    if let Some(effort) = &cfg.effort {
        return effort.clone();
    }
    match cfg.max_tokens.unwrap_or(0) {
        0 => "low".into(),
        1..=1024 => "low".into(),
        1025..=8192 => "medium".into(),
        _ => "high".into(),
    }
}

/// Joins a message's non-redacted [`ContentPart::Reasoning`] texts with `\n`.
///
/// Redacted reasoning is policy-hidden and must never reach the wire, so
/// those parts are skipped entirely rather than serialized in any form.
fn joined_reasoning(msg: &Message) -> String {
    let mut out = String::new();
    for part in &msg.content {
        if let ContentPart::Reasoning {
            text,
            redacted: false,
            ..
        } = part
        {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

/// Renders a user message's content, preserving text/image part order.
///
/// Text-only messages keep the plain-string `content` shape: it is what every
/// Chat Completions endpoint accepts, including non-multimodal ones that
/// reject content arrays. Only a message actually carrying an image switches
/// to the array form.
fn user_content(msg: &Message) -> Value {
    let has_image = msg
        .content
        .iter()
        .any(|part| matches!(part, ContentPart::Image { .. }));
    if !has_image {
        return Value::String(msg.joined_text());
    }
    let parts: Vec<Value> = msg
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(json!({"type": "text", "text": text})),
            ContentPart::Image { url, detail } => Some(image_content(url, detail.as_deref())),
            _ => None,
        })
        .collect();
    Value::Array(parts)
}

/// Renders an image with the Chat Completions `image_url` content shape.
fn image_content(url: &str, detail: Option<&str>) -> Value {
    let mut image_url = json!({"url": url});
    if let Some(detail) = detail {
        image_url
            .as_object_mut()
            .unwrap()
            .insert("detail".into(), Value::String(detail.to_owned()));
    }
    json!({"type": "image_url", "image_url": image_url})
}

/// Renders each image-bearing tool result's call id label and ordered images.
///
/// The request builder collects these parts across consecutive tool messages
/// and emits them in one user message after the run's tool replies.
fn tool_result_images(msg: &Message) -> Vec<Value> {
    let mut out = Vec::new();
    for part in &msg.content {
        let ContentPart::ToolResult(result) = part else {
            continue;
        };
        let images: Vec<Value> = result
            .content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Image { url, detail } => Some(image_content(url, detail.as_deref())),
                _ => None,
            })
            .collect();
        if !images.is_empty() {
            out.push(json!({
                "type": "text",
                "text": format!("Images from tool call {}:", result.call_id.as_str()),
            }));
            out.extend(images);
        }
    }
    out
}

/// Validates that every canonical content part has an OpenAI Chat
/// Completions projection. The serializer intentionally remains a small,
/// compatibility-oriented renderer, so parts it does not understand would
/// otherwise disappear silently. Rejecting them at the adapter boundary is
/// especially important for cache identities: an omitted stable part would
/// make the provider baseline describe a different prefix than Runtime
/// planned.
fn validate_openai_messages(request: &ProviderRequest) -> Result<(), ProviderError> {
    for message in &request.messages {
        let supported = match message.role {
            Role::System => message
                .content
                .iter()
                .all(|part| matches!(part, ContentPart::Text { .. })),
            Role::User => message
                .content
                .iter()
                .all(|part| matches!(part, ContentPart::Text { .. } | ContentPart::Image { .. })),
            Role::Assistant => message.content.iter().all(|part| {
                matches!(
                    part,
                    ContentPart::Text { .. }
                        | ContentPart::Reasoning {
                            redacted: false,
                            ..
                        }
                        | ContentPart::ToolCall(_)
                )
            }),
            Role::Tool => {
                !message.content.is_empty()
                    && message.content.iter().all(|part| {
                        matches!(part, ContentPart::ToolResult(result)
                            if result
                                .content
                                .iter()
                                .all(|nested| matches!(nested,
                                    ContentPart::Text { .. } | ContentPart::Image { .. })))
                    })
            }
        };
        if !supported {
            return Err(ProviderError::new(
                ProviderErrorKind::BadRequest,
                "OpenAI Chat Completions cannot represent one or more message content parts",
            ));
        }
    }
    Ok(())
}

/// Renders one canonical message into one or more OpenAI wire messages.
fn to_openai_messages(msg: &Message) -> Vec<Value> {
    match msg.role {
        Role::System => vec![json!({"role": "system", "content": msg.joined_text()})],
        Role::User => vec![json!({"role": "user", "content": user_content(msg)})],
        Role::Assistant => {
            // An assistant message whose only content was reasoning the
            // request projection omitted arrives empty rather than removed,
            // and an empty assistant message has nothing to say on this wire.
            if msg.content.is_empty() {
                return Vec::new();
            }
            let mut wire = json!({"role": "assistant", "content": msg.joined_text()});
            // Z.AI-style thinking endpoints require prior reasoning echoed
            // back on tool-call continuations as `reasoning_content`.
            let reasoning = joined_reasoning(msg);
            if !reasoning.is_empty() {
                wire.as_object_mut()
                    .unwrap()
                    .insert("reasoning_content".into(), Value::String(reasoning));
            }
            let tool_calls: Vec<Value> = msg
                .tool_calls()
                .map(|tc| {
                    json!({
                        "id": tc.id.as_str(),
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": tc.arguments.to_string(),
                        }
                    })
                })
                .collect();
            if !tool_calls.is_empty() {
                wire.as_object_mut()
                    .unwrap()
                    .insert("tool_calls".into(), Value::Array(tool_calls));
            }
            vec![wire]
        }
        Role::Tool => {
            // Emit one tool message per contained tool result.
            let mut out = Vec::new();
            for part in &msg.content {
                if let ContentPart::ToolResult(block) = part {
                    let mut text = block
                        .content
                        .iter()
                        .filter_map(|p| p.as_text())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if text.is_empty()
                        && block
                            .content
                            .iter()
                            .any(|part| matches!(part, ContentPart::Image { .. }))
                    {
                        text.push_str("[image result]");
                    }
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": block.call_id.as_str(),
                        "content": text,
                    }));
                }
            }
            out
        }
    }
}

// ---- OpenAI streaming wire types (all fields tolerant of omissions) ----

#[derive(Debug, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCallDelta>,
}

#[derive(Debug, Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: u32,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct FunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
    /// A few OpenAI-compatible gateways place the write count at the usage
    /// level instead of under `prompt_tokens_details`.
    #[serde(default)]
    cache_write_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    /// Some OpenAI-compatible gateways report tokens written to the prompt
    /// cache alongside the standard cached-read count. Keep the field
    /// optional so an omitted value remains distinguishable from `0`.
    #[serde(default)]
    cache_write_tokens: Option<u64>,
}

fn map_finish_reason(raw: &str) -> FinishReason {
    match raw {
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

fn stream_error() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Server,
        "OpenAI-compatible provider reported a stream error",
    )
    .retryable()
}

// Exact wire identifiers only: never infer a class from provider messages or
// recursively inspect gateway metadata (which may contain raw upstream bodies).
// Numeric gateway codes follow OpenRouter's HTTP-valued `error.code` and the
// explicit Z.ai business-code table: https://docs.z.ai/api-reference/api-code.
// CamelCase identifiers accommodate Azure-style errors; matching is otherwise
// exact, and unrecognized identifiers do not select a non-server class.
fn envelope_error_kind(value: &Value) -> Option<ProviderErrorKind> {
    let code = match value {
        Value::String(code) => code.to_ascii_lowercase(),
        Value::Number(code) => code.to_string(),
        _ => return None,
    };
    Some(match code.as_str() {
        "401"
        | "403"
        | "unauthorized"
        | "unauthenticated"
        | "forbidden"
        | "authentication_error"
        | "authenticationerror"
        | "invalidauthorization"
        | "insufficientauthorization"
        | "invalid_api_key"
        | "invalid_api_key_error"
        | "permission_error"
        | "permission_denied"
        | "permissiondenied"
        | "1000"
        | "1001"
        | "1003"
        | "1005"
        | "1220" => ProviderErrorKind::Auth,
        "402"
        | "insufficient_quota"
        | "usage_limit_reached"
        | "credit_balance_exhausted"
        | "1113"
        | "1308"
        | "1309"
        | "1310" => ProviderErrorKind::LimitExhausted,
        "429"
        | "rate_limit_error"
        | "rate_limit_exceeded"
        | "rate_limited"
        | "ratelimitexceeded"
        | "toomanyrequests"
        | "1302" => ProviderErrorKind::RateLimited,
        "invalid_request_error"
        | "invalid_request"
        | "invalidrequest"
        | "bad_request"
        | "model_not_found"
        | "not_found_error"
        | "context_length_exceeded"
        | "context_window_exceeded"
        | "1210"
        | "1211"
        | "1212"
        | "1213"
        | "1214"
        | "1215"
        | "1221"
        | "1222"
        | "1261"
        | "1301" => ProviderErrorKind::BadRequest,
        "server_error"
        | "api_error"
        | "overloaded_error"
        | "server_overloaded"
        | "server_is_overloaded"
        | "1305" => ProviderErrorKind::Server,
        _ => match code.parse::<u16>().ok()? {
            400..=499 => ProviderErrorKind::BadRequest,
            500..=599 => ProviderErrorKind::Server,
            _ => return None,
        },
    })
}

fn wire_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn retry_seconds_ms(value: &str) -> Option<u64> {
    let seconds: f64 = value.trim().parse().ok()?;
    // Duration performs checked conversion, rejecting negatives, NaN and
    // overflow rather than turning a malformed hint into an invented wait.
    let duration = Duration::try_from_secs_f64(seconds).ok()?;
    u64::try_from(duration.as_millis()).ok()
}

fn envelope_error(envelope: &Value, credentials: &RequestCredentials) -> ProviderError {
    let error = envelope.get("error").unwrap_or(envelope);
    let type_kind = error.get("type").and_then(envelope_error_kind);
    let code_kind = error.get("code").and_then(envelope_error_kind);
    // OpenAI uses the broad invalid_request_error type even for auth errors.
    // A recognized code or embedded status must take precedence over it.
    let kind = match (code_kind, type_kind) {
        // A gateway's generic 429 code does not erase explicit quota exhaustion.
        (Some(ProviderErrorKind::RateLimited), Some(ProviderErrorKind::LimitExhausted)) => {
            Some(ProviderErrorKind::LimitExhausted)
        }
        _ => code_kind,
    }
    .or(type_kind.filter(|kind| *kind != ProviderErrorKind::BadRequest))
    .or_else(|| {
        [error, envelope].into_iter().find_map(|object| {
            ["status", "status_code", "statusCode"]
                .into_iter()
                .find_map(|field| object.get(field).and_then(envelope_error_kind))
        })
    })
    .or(type_kind)
    .unwrap_or(ProviderErrorKind::Server);
    let message = match kind {
        ProviderErrorKind::Auth => "provider authentication rejected",
        ProviderErrorKind::RateLimited => "OpenAI-compatible provider rate limit exceeded",
        ProviderErrorKind::LimitExhausted => "OpenAI-compatible provider usage limit reached",
        ProviderErrorKind::BadRequest => "OpenAI-compatible provider rejected the request",
        _ => "OpenAI-compatible provider reported a stream error",
    };
    let mut mapped = ProviderError::new(kind, message);
    if matches!(
        kind,
        ProviderErrorKind::Server | ProviderErrorKind::RateLimited
    ) {
        mapped.retryable = true;
        mapped.retry_after_ms = error.get("retry_after_ms").and_then(wire_u64).or_else(|| {
            error.get("retry_after").and_then(|value| match value {
                Value::String(seconds) => retry_seconds_ms(seconds),
                Value::Number(seconds) => retry_seconds_ms(&seconds.to_string()),
                _ => None,
            })
        });
    }
    error_redaction::with_reason(
        mapped,
        error.get("message").and_then(Value::as_str),
        credentials,
    )
}

fn decode_stream_chunk(
    data: &str,
    credentials: &RequestCredentials,
) -> Result<StreamChunk, ProviderError> {
    let malformed = || {
        ProviderError::new(
            ProviderErrorKind::MalformedStream,
            "invalid OpenAI stream chunk",
        )
    };
    let value: Value = serde_json::from_str(data).map_err(|_| malformed())?;
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(envelope_error(&value, credentials));
    }
    serde_json::from_value(value).map_err(|_| malformed())
}

fn decode_stream_frame(
    data: &str,
    is_error: bool,
    credentials: &RequestCredentials,
) -> Result<StreamChunk, ProviderError> {
    if is_error {
        return Err(serde_json::from_str::<Value>(data)
            .map(|value| envelope_error(&value, credentials))
            .unwrap_or_else(|_| stream_error()));
    }
    decode_stream_chunk(data, credentials)
}

/// Applies the same pre-output credential fence and rate-limit policy to
/// complete frames, trailing frames and plain JSON response bodies.
struct EnvelopeRejectionContext {
    source: Option<Arc<dyn ProviderCredentialSource>>,
    target: ProviderCredentialTarget,
    revision: Option<ProviderCredentialRevision>,
    cancel: Cancellation,
    deadline: Deadline,
    clock: Arc<dyn Clock>,
    rate_limits: agent_runtime_core::provider::RateLimitSnapshot,
    retry_after_ms: Option<u64>,
}

impl EnvelopeRejectionContext {
    async fn classify(&self, mut error: ProviderError, saw_semantic_event: bool) -> ProviderError {
        if matches!(
            error.kind,
            ProviderErrorKind::Server | ProviderErrorKind::RateLimited
        ) {
            error.retry_after_ms = error.retry_after_ms.or(self.retry_after_ms);
        }
        if error.kind == ProviderErrorKind::RateLimited {
            if let Some(exhaustion) = ratelimit::classify_rejection(
                429,
                &self.rate_limits,
                error.retry_after_ms,
                self.clock.now().as_millis(),
            ) {
                error = ratelimit::apply_exhaustion(error, exhaustion);
            }
        }
        if saw_semantic_event {
            return error;
        }
        classify_auth_rejection(
            error,
            self.source.clone(),
            self.target.clone(),
            self.revision.clone(),
            &self.cancel,
            self.deadline,
            self.clock.clone(),
        )
        .await
    }
}

/// A cumulative cache usage snapshot gathered while an OpenAI stream is
/// running. Providers and gateways may send more than one usage frame; only
/// the final values become a normalized cache observation.
#[derive(Debug, Default)]
struct CacheObservationAccumulator {
    read_tokens: Option<u64>,
    write_tokens: Option<u64>,
    usage_delta: Option<UsageDelta>,
}

impl CacheObservationAccumulator {
    fn record(&mut self, read_tokens: Option<u64>, write_tokens: Option<u64>) {
        if read_tokens.is_some() {
            self.read_tokens = read_tokens;
        }
        if write_tokens.is_some() {
            self.write_tokens = write_tokens;
        }
    }

    fn has_observation(&self) -> bool {
        self.read_tokens.is_some() || self.write_tokens.is_some()
    }

    fn has_usage(&self) -> bool {
        self.usage_delta.is_some()
    }

    fn record_usage(&mut self, delta: UsageDelta) {
        if !delta.is_empty() {
            // OpenAI-compatible usage frames are cumulative. Retaining the
            // latest complete delta prevents a retry/stream adapter from
            // double-counting earlier cumulative frames.
            self.usage_delta = Some(delta);
        }
    }

    fn take_events(&mut self) -> Vec<ProviderStreamEvent> {
        let mut events = Vec::with_capacity(2);
        if let Some(delta) = self.usage_delta.take() {
            events.push(ProviderStreamEvent::Usage { delta });
        }
        let read_tokens = self.read_tokens.take();
        let write_tokens = self.write_tokens.take();
        if let Some(event) = ProviderStreamEvent::cache_observation(read_tokens, write_tokens) {
            events.push(event);
        }
        events
    }
}

/// Maps one decoded chunk to zero or more neutral events.
fn chunk_to_events(
    chunk: StreamChunk,
    out: &mut Vec<ProviderStreamEvent>,
    cache: &mut CacheObservationAccumulator,
) -> Option<FinishReason> {
    if let Some(usage) = chunk.usage {
        let cached = usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens);
        let written = usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cache_write_tokens)
            .or(usage.cache_write_tokens);
        let prompt = usage.prompt_tokens.unwrap_or(0);
        // Usage counters are disjoint. Provider cache fields are retained as
        // raw observations below, while the billing counters are bounded by
        // the reported input total so malformed gateway responses cannot
        // double-count input tokens.
        let cached_count = cached.unwrap_or(0).min(prompt);
        let write_count = written
            .unwrap_or(0)
            .min(prompt.saturating_sub(cached_count));
        let uncached = prompt
            .saturating_sub(cached_count)
            .saturating_sub(write_count);
        let mut delta = UsageDelta::new()
            .with(CounterKind::InputUncached, uncached)
            .with(CounterKind::Output, usage.completion_tokens.unwrap_or(0));
        if cached_count > 0 {
            delta.add(CounterKind::InputCached, cached_count);
        }
        if write_count > 0 {
            delta.add(CounterKind::CacheWrite, write_count);
        }
        cache.record(cached, written);
        if !delta.is_empty() {
            cache.record_usage(delta);
        }
    }
    let mut finish = None;
    for choice in chunk.choices {
        if let Some(reasoning) = choice.delta.reasoning_content {
            if !reasoning.is_empty() {
                out.push(ProviderStreamEvent::ReasoningDelta {
                    text: reasoning,
                    redacted: false,
                    // OpenAI-compatible streams carry no reasoning signature.
                    signature: None,
                });
            }
        }
        if let Some(content) = choice.delta.content {
            if !content.is_empty() {
                out.push(ProviderStreamEvent::TextDelta { text: content });
            }
        }
        for tc in choice.delta.tool_calls {
            let (name, args) = match tc.function {
                Some(f) => (f.name, f.arguments.unwrap_or_default()),
                None => (None, String::new()),
            };
            out.push(ProviderStreamEvent::ToolCallDelta {
                index: tc.index,
                id: tc.id,
                name,
                arguments_fragment: args,
            });
        }
        if let Some(reason) = choice.finish_reason {
            finish = Some(map_finish_reason(&reason));
        }
    }
    finish
}

#[async_trait]
impl<T: HttpTransport> Provider for OpenAiProvider<T> {
    fn credential_binding(
        &self,
    ) -> Option<agent_runtime_core::provider_credential::CredentialBinding<'_>> {
        self.credential_source
            .as_ref()
            .map(|source| source.binding(&self.credential_target))
    }

    fn loads_abilities_in_place(&self) -> bool {
        true
    }

    fn replays_prior_reasoning(&self) -> bool {
        self.config.prior_reasoning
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
            vendor: "openai-compatible".into(),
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
        super::audio::project(&mut request, false);
        if !request.hosted_tools.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Unsupported,
                "hosted web search is unsupported by Chat Completions",
            ));
        }
        super::tool_names::validate(&request)?;
        let tool_names = super::tool_names::ToolNames::new(&request);
        if request.model != self.config.model {
            return Err(ProviderError::new(
                ProviderErrorKind::BadRequest,
                "OpenAI request model does not match adapter model",
            ));
        }
        request
            .validate_cache_identity()
            .map_err(|error| ProviderError::new(ProviderErrorKind::BadRequest, error))?;
        validate_openai_messages(&request)?;
        let url = self.chat_completions_url()?;
        let payload = self.build_payload(&request, &ctx.session);
        let body = serde_json::to_vec(&payload)
            .map_err(|e| ProviderError::new(ProviderErrorKind::BadRequest, e.to_string()))?;
        let lease = self.acquire_credential(&ctx).await?;
        let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(lease) = lease.as_ref() {
            headers.push((
                "authorization".into(),
                format!("Bearer {}", lease.secret().expose()),
            ));
        }
        headers.extend(self.config.extra_headers.iter().cloned());

        let http = HttpRequest { url, headers, body };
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
                return Err(ProviderError::new(
                    ProviderErrorKind::Timeout,
                    "provider deadline elapsed",
                ));
            }
            result = &mut post => match result {
                Ok(response) => response,
                Err(error) => {
                    let error = error_redaction::sanitize(error, &credentials);
                    return Err(classify_auth_rejection(
                        error,
                        credential_source,
                        credential_target,
                        rejected_revision,
                        &ctx.cancel,
                        ctx.deadline,
                        clock,
                    ).await);
                }
            },
        };
        // Read before the body moves: these headers describe the credential
        // that served this attempt, and nothing downstream can recover them
        // once the stream is running.
        let rate_limits = ratelimit::snapshot_from_headers(&response.headers);
        let retry_after_ms = response
            .header("retry-after-ms")
            .and_then(|value| value.parse().ok())
            .or_else(|| response.header("retry-after").and_then(retry_seconds_ms));
        let mut bytes = response.body;
        let cancel = ctx.cancel.clone();
        let deadline = ctx.deadline;
        let credential_source = self.credential_source.clone();
        let credential_target = self.credential_target.clone();
        let rejected_revision = lease.as_ref().map(|lease| lease.revision().clone());
        let clock = self.clock.clone();

        let rejection = EnvelopeRejectionContext {
            source: credential_source.clone(),
            target: credential_target.clone(),
            revision: rejected_revision.clone(),
            cancel: cancel.clone(),
            deadline,
            clock: clock.clone(),
            rate_limits: rate_limits.clone(),
            retry_after_ms,
        };
        let out = stream! {
            // Emitted first so a consumer sees the limit state that governed
            // this attempt before any of its output.
            if !rate_limits.is_empty() {
                yield ProviderStreamEvent::RateLimit { snapshot: rate_limits };
            }
            let mut parser = super::sse::SseFrameParser::new();
            let mut pending_bytes = Vec::new();
            let mut body_prefix = String::new();
            let mut json_body = None::<String>;
            let mut body_mode_selected = false;
            let mut saw_chunk = false;
            let mut saw_semantic_event = false;
            let mut emitted_finish = false;
            let mut pending_finish = None;
            let mut cache = CacheObservationAccumulator::default();

            'outer: loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        for event in cache.take_events() {
                            yield event;
                        }
                        yield ProviderStreamEvent::Error {
                            error: ProviderError::new(ProviderErrorKind::Cancelled, "cancelled"),
                        };
                        return;
                    }
                    _ = wait_for_deadline(deadline, clock.as_ref()) => {
                        for event in cache.take_events() {
                            yield event;
                        }
                        yield ProviderStreamEvent::Error {
                            error: ProviderError::new(
                                ProviderErrorKind::Timeout,
                                "provider deadline elapsed",
                            ),
                        };
                        return;
                    }
                    chunk = bytes.next() => chunk,
                };
                let Some(chunk) = next else {
                    break;
                };
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(error) => {
                        let error = error_redaction::sanitize(error, &credentials);
                        let error = if saw_semantic_event {
                            if error.kind == ProviderErrorKind::Auth {
                                let mut rejected =
                                    ProviderError::new(ProviderErrorKind::Auth, error.message.clone());
                                rejected.metadata = error.metadata.clone();
                                rejected
                            } else {
                                error
                            }
                        } else {
                            classify_auth_rejection(
                                error,
                                credential_source.clone(),
                                credential_target.clone(),
                                rejected_revision.clone(),
                                &cancel,
                                deadline,
                                clock.clone(),
                            ).await
                        };
                        for event in cache.take_events() {
                            yield event;
                        }
                        yield ProviderStreamEvent::Error { error };
                        return;
                    }
                };
                let text = match push_utf8(&mut pending_bytes, &chunk) {
                    Ok(Some(text)) => text,
                    Ok(None) => continue,
                    Err(error) => {
                        for event in cache.take_events() {
                            yield event;
                        }
                        yield ProviderStreamEvent::Error { error };
                        return;
                    }
                };
                let text = if !body_mode_selected {
                    body_prefix.push_str(&text);
                    let prefix = body_prefix.trim_start();
                    if prefix.is_empty() {
                        continue;
                    }
                    body_mode_selected = true;
                    if prefix.starts_with('{') {
                        json_body = Some(std::mem::take(&mut body_prefix));
                        continue;
                    }
                    std::mem::take(&mut body_prefix)
                } else {
                    text
                };
                if let Some(body) = json_body.as_mut() {
                    body.push_str(&text);
                    continue;
                }
                parser.push_str(&text);
                for frame in parser.drain_frames() {
                    let data = frame.data.trim();
                    let is_error = frame.event.as_deref() == Some("error");
                    if data.is_empty() && !is_error {
                        continue;
                    }
                    if data == "[DONE]" && !is_error {
                        for event in cache.take_events() {
                            yield event;
                        }
                        yield ProviderStreamEvent::Finish {
                            reason: pending_finish.unwrap_or(FinishReason::Stop),
                        };
                        emitted_finish = true;
                        break 'outer;
                    }
                    match decode_stream_frame(data, is_error, &credentials) {
                        Ok(parsed) => {
                            saw_chunk = true;
                            let mut events = Vec::new();
                            let finish = chunk_to_events(parsed, &mut events, &mut cache);
                            saw_semantic_event |=
                                !events.is_empty()
                                    || finish.is_some()
                                    || cache.has_observation()
                                    || cache.has_usage();
                            for ev in events {
                                yield ev;
                            }
                            if pending_finish.is_none() {
                                pending_finish = finish;
                            }
                        }
                        Err(error) => {
                            for event in cache.take_events() {
                                yield event;
                            }
                            yield ProviderStreamEvent::Error {
                                error: rejection.classify(error, saw_semantic_event).await,
                            };
                            return;
                        }
                    }
                }
            }

            if !pending_bytes.is_empty() {
                for event in cache.take_events() {
                    yield event;
                }
                yield ProviderStreamEvent::Error {
                    error: ProviderError::new(
                        ProviderErrorKind::MalformedStream,
                        "OpenAI stream ended with incomplete UTF-8",
                    ),
                };
                return;
            }

            if let Some(body) = json_body {
                let error = decode_stream_chunk(&body, &credentials).err().unwrap_or_else(|| {
                    ProviderError::new(ProviderErrorKind::MalformedStream,
                        "OpenAI streaming response was not an SSE stream")
                });
                yield ProviderStreamEvent::Error {
                    error: rejection.classify(error, saw_semantic_event).await,
                };
                return;
            }

            // Flush any trailing partial frame.
            if !emitted_finish {
                if let Some(frame) = parser.finish() {
                    let data = frame.data.trim();
                    let is_error = frame.event.as_deref() == Some("error");
                    if data == "[DONE]" && !is_error {
                        for event in cache.take_events() {
                            yield event;
                        }
                        yield ProviderStreamEvent::Finish {
                            reason: pending_finish.unwrap_or(FinishReason::Stop),
                        };
                        emitted_finish = true;
                    } else if !data.is_empty() || is_error {
                        match decode_stream_frame(data, is_error, &credentials) {
                            Ok(parsed) => {
                                saw_chunk = true;
                                let mut events = Vec::new();
                                let finish = chunk_to_events(parsed, &mut events, &mut cache);
                                for ev in events {
                                    yield ev;
                                }
                                if pending_finish.is_none() {
                                    pending_finish = finish;
                                }
                            }
                            Err(error) => {
                                for event in cache.take_events() {
                                    yield event;
                                }
                                yield ProviderStreamEvent::Error {
                                    error: rejection.classify(error, saw_semantic_event).await,
                                };
                                return;
                            }
                        }
                    }
                }
            }

            // Always terminate with a Finish if the server ended the stream
            // without an explicit finish reason but did send content.
            if !emitted_finish && (saw_chunk || pending_finish.is_some()) {
                for event in cache.take_events() {
                    yield event;
                }
                yield ProviderStreamEvent::Finish {
                    reason: pending_finish.unwrap_or(FinishReason::Stop),
                };
            }
        };
        Ok(tool_names.restore_stream(Box::pin(out), true))
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn a_stream_rejection_carries_only_a_checked_provider_reason() {
        for (message, expected) in [
            ("Invalid\nargument", Some("Invalid argument")),
            ("Echoed openai-test-key", None),
            ("Echoed Bearer openai-test-key", None),
        ] {
            let frame = format!(
                "data: {}\n\n",
                json!({"error":{"type":"invalid_request_error","message":message}})
            );
            let provider = OpenAiProvider::new(
                ReplayTransport::new(vec![&frame]),
                OpenAiConfig::new("http://x/v1", "gpt-test")
                    .with_api_key(Secret::new("openai-test-key")),
            );
            let events = collect(
                provider
                    .stream(
                        ProviderRequest::new(ModelId::new("gpt-test"), vec![Message::user("hi")]),
                        ctx(),
                    )
                    .await
                    .unwrap(),
            )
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
                    .map(|reason| format!(
                        "OpenAI-compatible provider rejected the request: {reason}"
                    ))
                    .unwrap_or_else(|| "OpenAI-compatible provider rejected the request".into())
            );
            assert!(!format!("{events:?}").contains("openai-test-key"));
        }
    }
    use super::*;
    use agent_runtime_core::cancel::Cancellation;
    use agent_runtime_core::clock::{Deadline, Timestamp};
    use agent_runtime_core::content::ToolResultBlock;
    use agent_runtime_core::ids::ToolCallId;
    use agent_runtime_core::ids::{AttemptId, RequestId};
    use agent_runtime_core::provider::ProviderAttemptPurpose;
    use agent_runtime_core::provider::{
        CacheEndpointIdentity, CacheIdentity, CacheIdentityFragment, CacheRetentionContract,
        ProviderCacheBehavior, ProviderCacheContract,
    };
    use agent_runtime_registry::{Fingerprint, RegistryRevision};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A transport that replays fixed SSE byte chunks.
    #[derive(Debug)]
    struct ReplayTransport {
        chunks: Mutex<Option<Vec<Vec<u8>>>>,
        requests: Mutex<Vec<HttpRequest>>,
    }
    impl ReplayTransport {
        fn new(chunks: Vec<&str>) -> Self {
            Self::new_bytes(
                chunks
                    .into_iter()
                    .map(|chunk| chunk.as_bytes().to_vec())
                    .collect(),
            )
        }

        fn new_bytes(chunks: Vec<Vec<u8>>) -> Self {
            Self {
                chunks: Mutex::new(Some(chunks)),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().unwrap().clone()
        }
    }
    #[async_trait]
    impl HttpTransport for ReplayTransport {
        async fn post_stream(
            &self,
            request: HttpRequest,
        ) -> Result<super::super::transport::ByteStream, ProviderError> {
            self.requests.lock().unwrap().push(request);
            let chunks = self.chunks.lock().unwrap().take().unwrap_or_default();
            let out = stream! {
                for c in chunks {
                    yield Ok(c);
                }
            };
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

    #[derive(Debug)]
    struct FixedClock(Timestamp);

    impl Clock for FixedClock {
        fn now(&self) -> Timestamp {
            self.0
        }
    }

    #[derive(Debug)]
    struct ScriptedCredentialSource {
        acquisitions: Mutex<VecDeque<Result<ProviderCredentialLease, ProviderCredentialError>>>,
        invalidations: Mutex<VecDeque<Result<CredentialInvalidation, ProviderCredentialError>>>,
        acquire_calls: AtomicUsize,
        invalidated: Mutex<Vec<ProviderCredentialRevision>>,
    }

    impl ScriptedCredentialSource {
        fn new(
            acquisitions: Vec<Result<ProviderCredentialLease, ProviderCredentialError>>,
            invalidations: Vec<Result<CredentialInvalidation, ProviderCredentialError>>,
        ) -> Self {
            Self {
                acquisitions: Mutex::new(acquisitions.into()),
                invalidations: Mutex::new(invalidations.into()),
                acquire_calls: AtomicUsize::new(0),
                invalidated: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ProviderCredentialSource for ScriptedCredentialSource {
        async fn acquire(
            &self,
            _target: &ProviderCredentialTarget,
            _minimum_validity_ms: u64,
            _cancel: &Cancellation,
            _deadline: Deadline,
        ) -> Result<ProviderCredentialLease, ProviderCredentialError> {
            self.acquire_calls.fetch_add(1, Ordering::SeqCst);
            self.acquisitions
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(ProviderCredentialError::Unavailable))
        }

        async fn invalidate(
            &self,
            _target: &ProviderCredentialTarget,
            rejected_revision: &ProviderCredentialRevision,
            _rejection: ProviderAuthRejection,
            _cancel: &Cancellation,
            _deadline: Deadline,
        ) -> Result<CredentialInvalidation, ProviderCredentialError> {
            self.invalidated
                .lock()
                .unwrap()
                .push(rejected_revision.clone());
            self.invalidations
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(CredentialInvalidation::NoReplacement))
        }
    }

    #[derive(Debug)]
    struct PendingCredentialSource;

    #[async_trait]
    impl ProviderCredentialSource for PendingCredentialSource {
        async fn acquire(
            &self,
            _target: &ProviderCredentialTarget,
            _minimum_validity_ms: u64,
            _cancel: &Cancellation,
            _deadline: Deadline,
        ) -> Result<ProviderCredentialLease, ProviderCredentialError> {
            pending().await
        }

        async fn invalidate(
            &self,
            _target: &ProviderCredentialTarget,
            _rejected_revision: &ProviderCredentialRevision,
            _rejection: ProviderAuthRejection,
            _cancel: &Cancellation,
            _deadline: Deadline,
        ) -> Result<CredentialInvalidation, ProviderCredentialError> {
            pending().await
        }
    }

    #[derive(Debug, Default)]
    struct AuthRejectingTransport {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl HttpTransport for AuthRejectingTransport {
        async fn post_stream(
            &self,
            _request: HttpRequest,
        ) -> Result<super::super::transport::ByteStream, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ProviderError::new(
                ProviderErrorKind::Auth,
                "sensitive upstream rejection body",
            ))
        }
    }

    #[derive(Debug)]
    struct SemanticThenAuthTransport;

    #[async_trait]
    impl HttpTransport for SemanticThenAuthTransport {
        async fn post_stream(
            &self,
            _request: HttpRequest,
        ) -> Result<super::super::transport::ByteStream, ProviderError> {
            Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n".to_vec()),
                Err(ProviderError::new(
                    ProviderErrorKind::Auth,
                    "sensitive late rejection",
                )),
            ])))
        }
    }

    fn ctx() -> ProviderCallContext {
        ProviderCallContext {
            session: SessionId::new("session-test"),
            request_id: RequestId::new("r"),
            attempt_id: AttemptId::new("a"),
            cache_identity: None,
            purpose: ProviderAttemptPurpose::Ordinary,
            cancel: Cancellation::new(),
            deadline: Deadline::never(),
        }
    }

    async fn collect(mut s: ProviderStream) -> Vec<ProviderStreamEvent> {
        let mut out = Vec::new();
        while let Some(ev) = s.next().await {
            out.push(ev);
        }
        out
    }

    fn target() -> ProviderCredentialTarget {
        ProviderCredentialTarget::new("openrouter").expect("valid target")
    }

    fn lease(
        secret: &str,
        expires_at: Option<Timestamp>,
        revision: &str,
    ) -> ProviderCredentialLease {
        let revision = ProviderCredentialRevision::new(revision).expect("valid revision");
        match expires_at {
            Some(expiry) => {
                ProviderCredentialLease::expiring(Secret::new(secret), expiry, revision)
            }
            None => ProviderCredentialLease::non_expiring(Secret::new(secret), revision),
        }
    }

    #[test]
    fn chat_completions_loads_abilities_in_place_even_without_reasoning_replay() {
        let config = OpenAiConfig::new("http://x/v1", "glm").without_prior_reasoning();
        let provider = OpenAiProvider::new(ReplayTransport::new(vec![]), config);
        assert!(provider.loads_abilities_in_place());
    }

    #[tokio::test]
    async fn static_api_key_uses_the_credential_source_attempt_path() {
        let transport = ReplayTransport::new(vec![]);
        let mut config = OpenAiConfig::new("http://x/v1", "gpt-x");
        config.api_key = Some(Secret::new("static-key-canary"));
        let provider = OpenAiProvider::new(transport, config);
        let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);

        collect(provider.stream(request, ctx()).await.unwrap()).await;

        let requests = provider.transport().requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].headers.iter().any(|(name, value)| {
            name == "authorization" && value == "Bearer static-key-canary"
        }));
        assert!(!format!("{provider:?}").contains("static-key-canary"));
    }

    #[tokio::test]
    async fn renewable_lease_is_acquired_and_injected_per_attempt() {
        let source = Arc::new(ScriptedCredentialSource::new(
            vec![Ok(lease(
                "renewable-canary",
                Some(Timestamp(90_000)),
                "revision-canary",
            ))],
            vec![],
        ));
        let provider = OpenAiProvider::with_credential_source(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
            target(),
            source.clone(),
        )
        .unwrap()
        .with_clock(Arc::new(FixedClock(Timestamp(0))));
        let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);

        collect(provider.stream(request, ctx()).await.unwrap()).await;

        assert_eq!(source.acquire_calls.load(Ordering::SeqCst), 1);
        assert!(
            provider.transport().requests()[0]
                .headers
                .iter()
                .any(|(name, value)| name == "authorization" && value == "Bearer renewable-canary")
        );
        let debug = format!("{provider:?}");
        assert!(!debug.contains("renewable-canary"));
        assert!(!debug.contains("revision-canary"));
        assert!(!debug.contains("90000"));
    }

    #[tokio::test]
    async fn short_lease_is_rejected_before_provider_io() {
        let source = Arc::new(ScriptedCredentialSource::new(
            vec![Ok(lease(
                "too-short-canary",
                Some(Timestamp(120)),
                "short-revision",
            ))],
            vec![],
        ));
        let provider = OpenAiProvider::with_credential_source(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
            target(),
            source,
        )
        .unwrap()
        .with_clock(Arc::new(FixedClock(Timestamp(100))))
        .with_credential_minimum_validity_ms(30);
        let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);

        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("short lease is rejected");

        assert_eq!(error.kind, ProviderErrorKind::Auth);
        assert_eq!(
            error.message,
            "provider credential lease is not sufficiently valid"
        );
        assert!(provider.transport().requests().is_empty());
    }

    #[tokio::test]
    async fn pending_acquisition_observes_cancellation_and_deadline() {
        let cancelled = Cancellation::new();
        cancelled.cancel(agent_runtime_core::cancel::CancelReason::UserRequested);
        let cancelled_provider = OpenAiProvider::with_credential_source(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
            target(),
            Arc::new(PendingCredentialSource),
        )
        .unwrap();
        let mut cancelled_ctx = ctx();
        cancelled_ctx.cancel = cancelled;
        let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let error = cancelled_provider
            .stream(request, cancelled_ctx)
            .await
            .err()
            .expect("cancelled acquisition fails");
        assert_eq!(error.kind, ProviderErrorKind::Cancelled);
        assert!(cancelled_provider.transport().requests().is_empty());

        let timed_provider = OpenAiProvider::with_credential_source(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
            target(),
            Arc::new(PendingCredentialSource),
        )
        .unwrap();
        let mut timed_ctx = ctx();
        timed_ctx.deadline = Deadline::after(&SystemClock, 1);
        let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let error = tokio::time::timeout(
            Duration::from_millis(100),
            timed_provider.stream(request, timed_ctx),
        )
        .await
        .expect("credential deadline is enforced")
        .err()
        .expect("timed acquisition fails");
        assert_eq!(error.kind, ProviderErrorKind::Timeout);
        assert!(timed_provider.transport().requests().is_empty());
    }

    #[tokio::test]
    async fn pre_output_auth_rejection_invalidates_exact_revision() {
        let source = Arc::new(ScriptedCredentialSource::new(
            vec![Ok(lease("first-token", None, "revision-one"))],
            vec![Ok(CredentialInvalidation::ReplacementPossible)],
        ));
        let provider = OpenAiProvider::with_credential_source(
            AuthRejectingTransport::default(),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
            target(),
            source.clone(),
        )
        .unwrap();
        let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);

        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("authentication rejection fails the attempt");

        assert_eq!(error.kind, ProviderErrorKind::Auth);
        assert_eq!(error.message, "provider authentication rejected");
        assert_eq!(
            error.credential_recovery,
            Some(ProviderCredentialRecovery::RetryWithRenewedCredential)
        );
        assert_eq!(source.invalidated.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn auth_rejection_after_output_does_not_invalidate_or_recover() {
        let source = Arc::new(ScriptedCredentialSource::new(
            vec![Ok(lease("first-token", None, "revision-one"))],
            vec![Ok(CredentialInvalidation::ReplacementPossible)],
        ));
        let provider = OpenAiProvider::with_credential_source(
            SemanticThenAuthTransport,
            OpenAiConfig::new("http://x/v1", "gpt-x"),
            target(),
            source.clone(),
        )
        .unwrap();
        let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);

        let events = collect(provider.stream(request, ctx()).await.unwrap()).await;

        assert!(matches!(
            events.as_slice(),
            [
                ProviderStreamEvent::TextDelta { .. },
                ProviderStreamEvent::Error {
                    error: ProviderError {
                        kind: ProviderErrorKind::Auth,
                        credential_recovery: None,
                        ..
                    }
                }
            ]
        ));
        assert!(source.invalidated.lock().unwrap().is_empty());
    }

    #[test]
    fn conflicting_static_and_renewable_credentials_fail_before_io() {
        let mut config = OpenAiConfig::new("http://x/v1", "gpt-x");
        config.api_key = Some(Secret::new("static-canary"));
        let source = Arc::new(ScriptedCredentialSource::new(vec![], vec![]));

        let error = OpenAiProvider::with_credential_source(
            ReplayTransport::new(vec![]),
            config,
            target(),
            source.clone(),
        )
        .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert_eq!(source.acquire_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn invalid_destination_fails_before_credential_or_provider_io() {
        let source = Arc::new(ScriptedCredentialSource::new(
            vec![Ok(lease("unused", None, "unused-revision"))],
            vec![],
        ));
        let provider = OpenAiProvider::with_credential_source(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("provider.example/v1", "gpt-x"),
            target(),
            source.clone(),
        )
        .unwrap();
        let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);

        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("invalid destination fails");

        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert_eq!(source.acquire_calls.load(Ordering::SeqCst), 0);
        assert!(provider.transport().requests().is_empty());
    }

    #[test]
    fn configuration_debug_redacts_static_and_custom_header_values() {
        let mut config = OpenAiConfig::new("https://provider.example/v1", "gpt-x");
        config.api_key = Some(Secret::new("api-key-canary"));
        config
            .extra_headers
            .push(("x-private".into(), "header-canary".into()));

        let rendered = format!("{config:?}");
        assert!(rendered.contains("x-private"));
        assert!(!rendered.contains("api-key-canary"));
        assert!(!rendered.contains("header-canary"));
    }

    #[tokio::test]
    async fn parses_text_and_usage_and_finish() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,",
            "\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
            "data: [DONE]\n\n",
        );
        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![sse]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![Message::user("hi")]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;

        let text: String = events
            .iter()
            .filter_map(|e| match e {
                ProviderStreamEvent::TextDelta { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello");
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderStreamEvent::CacheObservation {
                read_tokens: Some(4),
                write_tokens: None,
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderStreamEvent::Finish {
                reason: FinishReason::Stop
            }
        )));
    }

    #[tokio::test]
    async fn cache_observation_preserves_zero_write_and_omission_independently() {
        let cases = [
            (
                "zero-read",
                "{\"prompt_tokens\":10,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":0}}",
                Some(0),
                None,
                0,
                0,
            ),
            (
                "omitted",
                "{\"prompt_tokens\":10,\"completion_tokens\":2}",
                None,
                None,
                0,
                0,
            ),
            (
                "write-only",
                "{\"prompt_tokens\":10,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cache_write_tokens\":3}}",
                None,
                Some(3),
                0,
                3,
            ),
        ];

        for (name, usage, expected_read, expected_write, cached, written) in cases {
            let body = format!(
                "data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{usage}}}\n\ndata: [DONE]\n\n"
            );
            let provider = OpenAiProvider::new(
                ReplayTransport::new(vec![body.as_str()]),
                OpenAiConfig::new("http://x/v1", "gpt-x"),
            );
            let request = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
            let events = collect(provider.stream(request, ctx()).await.unwrap()).await;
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
    async fn cumulative_usage_frames_emit_one_final_cache_observation() {
        let sse = concat!(
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":0,\"prompt_tokens_details\":{\"cached_tokens\":2,\"cache_write_tokens\":1}}}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1,\"prompt_tokens_details\":{\"cached_tokens\":4,\"cache_write_tokens\":2}}}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![sse]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let events = collect(
            provider
                .stream(
                    ProviderRequest::new(ModelId::new("gpt-x"), vec![Message::user("hi")]),
                    ctx(),
                )
                .await
                .unwrap(),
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
        assert_eq!(observations, vec![(Some(4), Some(2))]);
        let usage_events: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ProviderStreamEvent::Usage { delta } => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(usage_events.len(), 1, "cumulative usage is emitted once");
        assert_eq!(
            usage_events[0].get(CounterKind::InputCached),
            4,
            "the final cumulative read is not double-counted"
        );
        assert_eq!(usage_events[0].get(CounterKind::CacheWrite), 2);
        let cache_index = events
            .iter()
            .position(|event| matches!(event, ProviderStreamEvent::CacheObservation { .. }))
            .expect("cache observation");
        let finish_index = events
            .iter()
            .position(|event| matches!(event, ProviderStreamEvent::Finish { .. }))
            .expect("finish");
        assert!(cache_index < finish_index);
    }

    /// A replay transport that also reports response headers.
    #[derive(Debug)]
    struct HeaderTransport {
        body: &'static str,
        headers: Vec<(String, String)>,
    }

    impl HeaderTransport {
        fn new(body: &'static str, headers: &[(&str, &str)]) -> Self {
            Self {
                body,
                headers: headers
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
            }
        }
    }

    #[async_trait]
    impl HttpTransport for HeaderTransport {
        async fn post_stream(
            &self,
            _request: HttpRequest,
        ) -> Result<super::super::transport::ByteStream, ProviderError> {
            let body = self.body;
            Ok(Box::pin(stream! { yield Ok(body.as_bytes().to_vec()); }))
        }

        async fn post_response(
            &self,
            request: HttpRequest,
        ) -> Result<super::super::transport::HttpResponse, ProviderError> {
            Ok(super::super::transport::HttpResponse {
                status: 200,
                headers: self.headers.clone(),
                body: self.post_stream(request).await?,
            })
        }
    }

    const MINIMAL_SSE: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    #[tokio::test]
    async fn reported_rate_limit_headers_reach_the_stream_before_any_output() {
        let p = OpenAiProvider::new(
            HeaderTransport::new(
                MINIMAL_SSE,
                &[
                    ("x-ratelimit-limit-tokens", "1000"),
                    ("x-ratelimit-remaining-tokens", "180"),
                    ("x-ratelimit-reset-tokens", "6m0s"),
                ],
            ),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![Message::user("hi")]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;

        let ProviderStreamEvent::RateLimit { snapshot } = &events[0] else {
            panic!(
                "the snapshot must arrive before any output, got {:?}",
                events[0]
            );
        };
        let window = snapshot.most_consumed().expect("a reported window");
        assert_eq!(window.used_percent_or_derived(), Some(82.0));
        assert_eq!(window.resets_in_ms, Some(360_000));
        // Nothing about the credential travels with the observation.
        assert!(!format!("{snapshot:?}").contains("Bearer"));
    }

    #[tokio::test]
    async fn a_response_without_limit_headers_emits_no_snapshot() {
        let p = OpenAiProvider::new(
            HeaderTransport::new(MINIMAL_SSE, &[("content-type", "text/event-stream")]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![Message::user("hi")]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;

        // Absence stays absence: no zeroed meter is invented for the consumer.
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderStreamEvent::RateLimit { .. }))
        );
    }

    #[tokio::test]
    async fn a_transport_that_reports_no_headers_still_streams() {
        // The default `post_response` path: `ReplayTransport` implements only
        // the byte-stream method.
        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![MINIMAL_SSE]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![Message::user("hi")]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderStreamEvent::RateLimit { .. }))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderStreamEvent::Finish {
                reason: FinishReason::Stop
            }
        )));
    }

    #[tokio::test]
    async fn reads_usage_trailer_after_finish_reason() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,",
            "\"completion_tokens\":1}}\n\n",
            "data: [DONE]\n\n",
        );
        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![sse]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;

        let usage_index = events
            .iter()
            .position(|event| matches!(event, ProviderStreamEvent::Usage { .. }))
            .expect("usage trailer is retained");
        let finish_index = events
            .iter()
            .position(|event| matches!(event, ProviderStreamEvent::Finish { .. }))
            .expect("finish is emitted");
        assert!(usage_index < finish_index);
    }

    #[tokio::test]
    async fn buffers_multibyte_utf8_across_http_chunks() {
        let bytes = "data: {\"choices\":[{\"delta\":{\"content\":\"hé\"}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                     data: [DONE]\n\n"
            .as_bytes()
            .to_vec();
        let split = bytes
            .windows(2)
            .position(|pair| pair == "é".as_bytes())
            .expect("multibyte character")
            + 1;
        let chunks = vec![bytes[..split].to_vec(), bytes[split..].to_vec()];
        let p = OpenAiProvider::new(
            ReplayTransport::new_bytes(chunks),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;
        assert!(
            events.iter().any(
                |event| matches!(event, ProviderStreamEvent::TextDelta { text } if text == "hé")
            )
        );
    }

    #[tokio::test]
    async fn serializes_normalized_request_options() {
        use agent_runtime_core::provider::{StructuredOutputConfig, ToolSchema};

        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let mut req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        req.tools.push(ToolSchema {
            name: "lookup".into(),
            description: "look up".into(),
            input_schema: json!({"type": "object"}),
        });
        req.tool_choice = ToolChoice::Named("lookup".into());
        req.structured_output = Some(StructuredOutputConfig {
            schema: json!({"type": "object", "required": ["answer"]}),
            name: Some("answer_schema".into()),
        });
        req.vendor_extensions = json!({"service_tier": "priority"});

        let payload = p.build_payload(&req, &SessionId::new("session-test"));
        assert_eq!(payload["tool_choice"]["function"]["name"], "lookup");
        assert_eq!(
            payload["response_format"]["json_schema"]["name"],
            "answer_schema"
        );
        assert_eq!(payload["service_tier"], "priority");
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_idle_byte_stream() {
        use agent_runtime_core::cancel::CancelReason;

        let p = OpenAiProvider::new(PendingTransport, OpenAiConfig::new("http://x/v1", "gpt-x"));
        let cancel = Cancellation::new();
        let call_ctx = ProviderCallContext {
            session: SessionId::new("session-test"),
            request_id: RequestId::new("r"),
            attempt_id: AttemptId::new("a"),
            cache_identity: None,
            purpose: ProviderAttemptPurpose::Ordinary,
            cancel: cancel.clone(),
            deadline: Deadline::never(),
        };
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let stream = p.stream(req, call_ctx).await.unwrap();
        cancel.cancel(CancelReason::UserRequested);

        let events = tokio::time::timeout(Duration::from_millis(100), collect(stream))
            .await
            .expect("idle stream observes cancellation");
        assert!(matches!(
            events.last(),
            Some(ProviderStreamEvent::Error {
                error: ProviderError {
                    kind: ProviderErrorKind::Cancelled,
                    ..
                }
            })
        ));
    }

    #[tokio::test]
    async fn deadline_interrupts_an_idle_byte_stream() {
        let p = OpenAiProvider::new(PendingTransport, OpenAiConfig::new("http://x/v1", "gpt-x"));
        let call_ctx = ProviderCallContext {
            session: SessionId::new("session-test"),
            request_id: RequestId::new("r"),
            attempt_id: AttemptId::new("a"),
            cache_identity: None,
            purpose: ProviderAttemptPurpose::Ordinary,
            cancel: Cancellation::new(),
            deadline: Deadline::after(&SystemClock, 1),
        };
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        match p.stream(req, call_ctx).await {
            Err(error) => assert_eq!(error.kind, ProviderErrorKind::Timeout),
            Ok(stream) => {
                let events = tokio::time::timeout(Duration::from_millis(100), collect(stream))
                    .await
                    .expect("idle stream observes deadline");
                assert!(matches!(
                    events.last(),
                    Some(ProviderStreamEvent::Error {
                        error: ProviderError {
                            kind: ProviderErrorKind::Timeout,
                            ..
                        }
                    })
                ));
            }
        }
    }

    #[tokio::test]
    async fn malformed_chunk_yields_structured_error() {
        let sse = "data: {not json}\n\n";
        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![sse]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;
        assert!(matches!(
            events.last().unwrap(),
            ProviderStreamEvent::Error {
                error: ProviderError {
                    kind: ProviderErrorKind::MalformedStream,
                    ..
                }
            }
        ));
    }

    #[tokio::test]
    async fn provider_error_frame_is_terminal_and_redaction_safe() {
        let secret = "sk-must-not-escape";
        let sse = format!(
            "event: error\ndata: {{\"error\":{{\"message\":\"echoed {secret}\"}}}}\n\n\
             data: [DONE]\n\n"
        );
        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![&sse]),
            OpenAiConfig::new("http://x/v1", "gpt-x").with_api_key(Secret::new(secret)),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;

        assert_eq!(events.len(), 1, "the trailing [DONE] must not be consumed");
        let ProviderStreamEvent::Error { error } = &events[0] else {
            panic!("expected a terminal provider error, got {events:?}");
        };
        assert_eq!(error.kind, ProviderErrorKind::Server);
        assert!(error.retryable);
        assert!(!format!("{error:?}").contains(secret));
    }

    #[tokio::test]
    async fn auth_envelope_is_not_retryable_and_invalidates_exact_revision_once() {
        for chunks in [
            vec![
                "data: {\"error\":{\"type\":\"invalid_request_error\",\"code\":\"invalid_api_key\",\"message\":\"secret-canary\"}}\n\ndata: [DONE]\n\n",
            ],
            vec!["event: error\ndata: {\"error\":{\"code\":401}}\n\n"],
            vec!["data: {\"error\":{\"status_code\":\"403\"}}"],
            vec!["event: error\ndata: {\"type\":\"authentication_error\"}"],
            vec![
                "data: {\"error\":{\"code\":\"future_auth_code\",\"type\":\"invalid_request_error\"},\"statusCode\":401}\n\n",
            ],
            vec![
                " \n",
                "{\"error\":{\"code\":\"1003\",",
                "\"message\":\"rejected Bearer token-canary\"}}",
            ],
        ] {
            let source = Arc::new(ScriptedCredentialSource::new(
                vec![Ok(lease("token-canary", None, "revision-canary"))],
                vec![Ok(CredentialInvalidation::ReplacementPossible)],
            ));
            let provider = OpenAiProvider::with_credential_source(
                ReplayTransport::new(chunks),
                OpenAiConfig::new("http://x/v1", "gpt-x"),
                target(),
                source.clone(),
            )
            .unwrap();
            let events = collect(
                provider
                    .stream(ProviderRequest::new(ModelId::new("gpt-x"), vec![]), ctx())
                    .await
                    .unwrap(),
            )
            .await;
            let [ProviderStreamEvent::Error { error }] = events.as_slice() else {
                panic!("expected one terminal authentication error");
            };
            assert_eq!(error.kind, ProviderErrorKind::Auth);
            assert!(!crate::retry::is_retryable(error));
            assert_eq!(
                error.credential_recovery,
                Some(ProviderCredentialRecovery::RetryWithRenewedCredential)
            );
            assert_eq!(
                *source.invalidated.lock().unwrap(),
                vec![ProviderCredentialRevision::new("revision-canary").unwrap()]
            );
            assert_eq!(source.acquire_calls.load(Ordering::SeqCst), 1);
            assert_eq!(provider.transport().requests().len(), 1);
            // A checked reason may be carried; the credential and its
            // revision never are, and a reason echoing the token is dropped.
            let rendered = format!("{events:?}");
            assert!(!rendered.contains("token-canary"), "{rendered}");
            assert!(!rendered.contains("revision-canary"), "{rendered}");
        }
    }

    #[tokio::test]
    async fn rate_limit_envelope_preserves_retry_hint() {
        for (body, headers, expected) in [
            (
                "data: {\"error\":{\"type\":\"rate_limit_error\",\"retry_after_ms\":1250}}\n\n",
                vec![],
                Some(1250),
            ),
            (
                "event: error\ndata: {\"error\":{\"code\":429,\"retry_after\":\"1.5\"}}",
                vec![],
                Some(1500),
            ),
            (
                "data: {\"error\":{\"code\":\"1302\"}}\n\n",
                vec![("Retry-After", "2")],
                Some(2000),
            ),
            (
                "data: {\"error\":{\"status\":429}}\n\n",
                vec![("retry-after", "garbage")],
                None,
            ),
            (
                "{\"error\":{\"code\":\"RateLimitExceeded\"}}",
                vec![("retry-after-ms", "123")],
                Some(123),
            ),
        ] {
            let provider = OpenAiProvider::new(
                HeaderTransport::new(body, &headers),
                OpenAiConfig::new("http://x/v1", "gpt-x"),
            );
            let events = collect(
                provider
                    .stream(ProviderRequest::new(ModelId::new("gpt-x"), vec![]), ctx())
                    .await
                    .unwrap(),
            )
            .await;
            let [ProviderStreamEvent::Error { error }] = events.as_slice() else {
                panic!("expected rate limit error");
            };
            assert_eq!(error.kind, ProviderErrorKind::RateLimited);
            assert_eq!(error.retry_after_ms, expected);
            assert!(crate::retry::is_retryable(error));
        }
    }

    #[test]
    fn malformed_retry_hints_are_ignored_and_unknown_codes_use_known_types() {
        for hint in [
            json!(-1),
            json!("NaN"),
            json!("inf"),
            json!("1e100"),
            json!({"seconds":1}),
        ] {
            let error = decode_stream_chunk(&json!({"error":{"code":"new_code", "type":"rate_limit_error", "retry_after":hint}}).to_string(), &RequestCredentials::default()).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::RateLimited);
            assert_eq!(error.retry_after_ms, None);
        }
    }

    #[tokio::test]
    async fn rate_limit_envelope_with_spent_headers_uses_existing_exhaustion_policy() {
        let provider = OpenAiProvider::new(
            HeaderTransport::new(
                "data: {\"error\":{\"code\":429}}\n\n",
                &[
                    ("x-ratelimit-limit-requests", "100"),
                    ("x-ratelimit-remaining-requests", "0"),
                    ("x-ratelimit-reset-requests", "2s"),
                ],
            ),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        )
        .with_clock(Arc::new(FixedClock(Timestamp(1000))));
        let events = collect(
            provider
                .stream(ProviderRequest::new(ModelId::new("gpt-x"), vec![]), ctx())
                .await
                .unwrap(),
        )
        .await;
        let [
            ProviderStreamEvent::RateLimit { .. },
            ProviderStreamEvent::Error { error },
        ] = events.as_slice()
        else {
            panic!("expected limit snapshot and error");
        };
        assert_eq!(error.kind, ProviderErrorKind::LimitExhausted);
        assert_eq!(error.limit_resets_at_ms, Some(3000));
        assert!(!crate::retry::is_retryable(error));
    }

    #[test]
    fn invalid_request_envelope_is_non_retryable_including_context_length() {
        for error in [
            json!({"type":"invalid_request_error"}),
            json!({"code":"InvalidRequest"}),
            json!({"type":"invalid_request_error", "code":"context_length_exceeded"}),
            json!({"code":"1261"}),
            json!({"status_code":422}),
        ] {
            let error = decode_stream_chunk(
                &json!({"error":error}).to_string(),
                &RequestCredentials::default(),
            )
            .unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::BadRequest);
            assert!(!crate::retry::is_retryable(&error));
        }
    }

    #[test]
    fn quota_envelope_is_non_retryable_limit_exhaustion() {
        for error in [
            json!({"code":"insufficient_quota"}),
            json!({"code":429,"type":"insufficient_quota"}),
            json!({"type":"usage_limit_reached"}),
            json!({"code":"1113"}),
            json!({"code":402}),
        ] {
            let error = decode_stream_chunk(
                &json!({"error":error}).to_string(),
                &RequestCredentials::default(),
            )
            .unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::LimitExhausted);
            assert!(!crate::retry::is_retryable(&error));
        }
    }

    #[test]
    fn unknown_envelope_stays_server_without_disclosing_payload() {
        for error in [
            json!({"code":"future_error", "message":"invalid API key secret-canary", "metadata":{"raw":"secret-canary"}}),
            json!("secret-canary"),
            json!({"code":9999}),
            json!({"type":"overloaded_error"}),
        ] {
            let error = decode_stream_chunk(
                &json!({"error":error}).to_string(),
                &RequestCredentials::from_request(&HttpRequest {
                    url: "https://test.invalid".into(),
                    headers: vec![("authorization".into(), "Bearer secret-canary".into())],
                    body: Vec::new(),
                }),
            )
            .unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::Server);
            assert!(crate::retry::is_retryable(&error));
            assert!(!format!("{error:?}").contains("canary"));
        }
    }

    #[tokio::test]
    async fn auth_envelope_after_visible_output_keeps_post_output_semantics() {
        for output in [
            "{\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}",
            "{\"choices\":[{\"delta\":{\"reasoning_content\":\"partial\"}}]}",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"tool\"}}]}}]}",
            "{\"usage\":{\"prompt_tokens\":1}}",
            "{\"usage\":{\"prompt_tokens_details\":{\"cached_tokens\":0}}}",
            "{\"choices\":[{\"finish_reason\":\"stop\"}]}",
        ] {
            for ending in ["\n\n", ""] {
                let body = format!(
                    "data: {output}\n\nevent: error\ndata: {{\"error\":{{\"code\":\"invalid_api_key\",\"message\":\"secret-canary\"}}}}{ending}"
                );
                let source = Arc::new(ScriptedCredentialSource::new(
                    vec![Ok(lease("token", None, "revision"))],
                    vec![Ok(CredentialInvalidation::ReplacementPossible)],
                ));
                let provider = OpenAiProvider::with_credential_source(
                    ReplayTransport::new(vec![&body]),
                    OpenAiConfig::new("http://x/v1", "gpt-x"),
                    target(),
                    source.clone(),
                )
                .unwrap();
                let events = collect(
                    provider
                        .stream(ProviderRequest::new(ModelId::new("gpt-x"), vec![]), ctx())
                        .await
                        .unwrap(),
                )
                .await;
                let Some(ProviderStreamEvent::Error { error }) = events.last() else {
                    panic!("expected auth error");
                };
                assert_eq!(error.kind, ProviderErrorKind::Auth);
                assert_eq!(error.credential_recovery, None);
                assert!(!crate::retry::is_retryable(error));
                assert!(source.invalidated.lock().unwrap().is_empty());
                assert_eq!(provider.transport().requests().len(), 1);
                assert!(
                    error.message.ends_with(": secret-canary"),
                    "{}",
                    error.message
                );
            }
        }
    }

    #[tokio::test]
    async fn unnamed_provider_error_envelope_is_not_accepted_as_an_empty_chunk() {
        let sse = concat!(
            "data: {\"error\":{\"message\":\"overloaded\",\"type\":\"server_error\"}}\n\n",
            "data: [DONE]\n\n",
        );
        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![sse]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;

        assert!(matches!(
            events.as_slice(),
            [ProviderStreamEvent::Error {
                error: ProviderError {
                    kind: ProviderErrorKind::Server,
                    retryable: true,
                    ..
                }
            }]
        ));
    }

    #[test]
    fn assistant_reasoning_is_echoed_as_reasoning_content() {
        use agent_runtime_core::content::ToolCall;
        use agent_runtime_core::ids::ToolCallId;

        let msg = Message::assistant(vec![
            ContentPart::Reasoning {
                text: "step one".into(),
                redacted: false,
                signature: None,
                producer: None,
            },
            ContentPart::Reasoning {
                text: "step two".into(),
                redacted: false,
                signature: None,
                producer: None,
            },
            ContentPart::text("calling a tool"),
            ContentPart::ToolCall(ToolCall {
                id: ToolCallId::new("c1"),
                name: "lookup".into(),
                arguments: json!({"q": 1}),
            }),
        ]);
        let wire = to_openai_messages(&msg);

        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["reasoning_content"], "step one\nstep two");
        assert_eq!(wire[0]["content"], "calling a tool");
        assert_eq!(wire[0]["tool_calls"][0]["id"], "c1");
        assert_eq!(wire[0]["tool_calls"][0]["function"]["name"], "lookup");
    }

    #[test]
    fn same_producer_reasoning_keeps_openai_request_bytes() {
        use crate::reasoning_history_tests::{history, producer, request};

        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let current = producer("openai-compatible", "gpt-x");
        let canonical = history(Some(current.clone()), false);
        let own = request(&canonical, &current, &provider);
        assert_eq!(own.messages, canonical);
        let legacy = request(&history(None, false), &current, &provider);
        validate_openai_messages(&own).unwrap();
        validate_openai_messages(&legacy).unwrap();
        let session = SessionId::new("s");
        assert_eq!(
            serde_json::to_vec(&provider.build_payload(&own, &session)).unwrap(),
            serde_json::to_vec(&provider.build_payload(&legacy, &session)).unwrap()
        );
    }

    #[test]
    fn foreign_reasoning_is_omitted_before_openai_validation() {
        use crate::reasoning_history_tests::{
            assert_no_foreign_reasoning, history, producer, request,
        };

        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let current = producer("openai-compatible", "gpt-x");
        let canonical = history(Some(producer("foreign-provider", "foreign-model")), true);
        let unprojected = ProviderRequest::new(current.model.clone(), canonical.clone());
        assert!(validate_openai_messages(&unprojected).is_err());
        let projected = request(&canonical, &current, &provider);
        validate_openai_messages(&projected).unwrap();
        assert_eq!(projected.messages.len(), canonical.len());
        assert!(projected.messages[2].content.is_empty());
        let body = provider.build_payload(&projected, &SessionId::new("s"));
        assert_no_foreign_reasoning(&body);
        // The projection keeps the emptied assistant message in place so
        // history indices hold; the wire then drops it, as it does for any
        // content-less assistant message.
        let wire = body["messages"].as_array().expect("messages array");
        assert_eq!(wire.len(), canonical.len() - 1);
        assert_eq!(wire[2], json!({"role": "user", "content": "continue"}));
    }

    #[test]
    fn user_images_become_ordered_multimodal_content() {
        let msg = Message {
            role: Role::User,
            content: vec![
                ContentPart::text("what is in this screenshot?"),
                ContentPart::Image {
                    url: "data:image/png;base64,AAAA".into(),
                    detail: Some("high".into()),
                },
                ContentPart::Image {
                    url: "data:image/png;base64,BBBB".into(),
                    detail: None,
                },
            ],
        };
        let wire = to_openai_messages(&msg);

        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["role"], "user");
        let content = wire[0]["content"].as_array().expect("content array");
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "what is in this screenshot?");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert_eq!(content[1]["image_url"]["detail"], "high");
        assert_eq!(content[2]["image_url"]["url"], "data:image/png;base64,BBBB");
        assert!(content[2]["image_url"].get("detail").is_none());
    }

    #[test]
    fn text_only_user_messages_keep_the_plain_string_shape() {
        let msg = Message::user("no images here");
        let wire = to_openai_messages(&msg);
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["content"], "no images here");
    }

    #[tokio::test]
    async fn request_model_mismatch_is_rejected_before_openai_transport() {
        let transport = ReplayTransport::new(vec![MINIMAL_SSE]);
        let provider = OpenAiProvider::new(transport, OpenAiConfig::new("http://x/v1", "gpt-x"));
        let request = ProviderRequest::new(ModelId::new("gpt-other"), vec![Message::user("hi")]);
        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("adapter must reject a request for another model");
        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert!(provider.transport().requests().is_empty());
    }

    #[test]
    fn redacted_reasoning_never_reaches_the_wire() {
        let msg = Message::assistant(vec![
            ContentPart::Reasoning {
                text: "hidden".into(),
                redacted: true,
                signature: None,
                producer: None,
            },
            ContentPart::text("visible"),
        ]);
        let wire = to_openai_messages(&msg);

        assert_eq!(wire.len(), 1);
        assert!(wire[0].get("reasoning_content").is_none());
        assert!(!wire[0].to_string().contains("hidden"));
    }

    #[tokio::test]
    async fn stable_assistant_image_is_rejected_before_transport_or_cache_baseline() {
        let transport = ReplayTransport::new(vec![]);
        let provider = OpenAiProvider::new(transport, OpenAiConfig::new("http://x/v1", "gpt-x"));
        let request = ProviderRequest::new(
            ModelId::new("gpt-x"),
            vec![Message::assistant(vec![ContentPart::Image {
                url: "https://example.test/image.png".into(),
                detail: None,
            }])],
        )
        .with_cache_identity(cache_identity("route-a", "stable-v1"))
        .with_cache_boundary(agent_runtime_core::provider::ProviderCacheBoundary::new(
            0, 0, 1,
        ));
        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("unsupported stable content must fail closed");
        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert!(provider.transport().requests().is_empty());
    }

    #[tokio::test]
    async fn stable_tool_result_image_reaches_transport_as_a_following_user_message() {
        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![MINIMAL_SSE]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let request = ProviderRequest::new(
            ModelId::new("gpt-x"),
            vec![Message::tool_result(ToolResultBlock {
                call_id: ToolCallId::new("call-1"),
                name: "vision".into(),
                content: vec![
                    ContentPart::text("screenshot captured"),
                    ContentPart::Image {
                        url: "data:image/png;base64,AAAA".into(),
                        detail: Some("high".into()),
                    },
                    ContentPart::text("ready"),
                ],
                is_error: false,
            })],
        )
        .with_cache_boundary(agent_runtime_core::provider::ProviderCacheBoundary::new(
            0, 0, 1,
        ));
        collect(provider.stream(request, ctx()).await.unwrap()).await;
        let requests = provider.transport().requests();
        assert_eq!(requests.len(), 1);
        let payload: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(
            payload["messages"],
            json!([
                {"role": "tool", "tool_call_id": "call-1", "content": "screenshot captured\nready"},
                {"role": "user", "content": [
                    {"type": "text", "text": "Images from tool call call-1:"},
                    {"type": "image_url", "image_url": {
                        "url": "data:image/png;base64,AAAA", "detail": "high",
                    }},
                ]},
            ])
        );
    }

    #[test]
    fn tool_result_images_are_grouped_per_run_in_result_order() {
        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let result = |id: &str, content| {
            ContentPart::ToolResult(ToolResultBlock {
                call_id: ToolCallId::new(id),
                name: "vision".into(),
                content,
                is_error: false,
            })
        };
        let image = |url: &str, detail: Option<&str>| ContentPart::Image {
            url: url.into(),
            detail: detail.map(str::to_owned),
        };
        let request = ProviderRequest::new(
            ModelId::new("gpt-x"),
            vec![
                Message {
                    role: Role::Tool,
                    content: vec![
                        result("c1", vec![image("https://example.test/1.png", None)]),
                        result("c2", vec![ContentPart::text("text only")]),
                    ],
                },
                Message {
                    role: Role::Tool,
                    content: vec![result("c3", vec![ContentPart::text("between images")])],
                },
                Message {
                    role: Role::Tool,
                    content: vec![result(
                        "c4",
                        vec![
                            image("data:image/png;base64,AAAA", Some("high")),
                            ContentPart::text("first"),
                            ContentPart::text(""),
                            image("data:image/jpeg;base64,BBBB", None),
                            ContentPart::text("last"),
                        ],
                    )],
                },
                Message::assistant(vec![ContentPart::text("next run")]),
                Message {
                    role: Role::Tool,
                    content: vec![result(
                        "c5",
                        vec![
                            ContentPart::text(""),
                            image("https://example.test/5.png", Some("low")),
                        ],
                    )],
                },
            ],
        );
        let canonical = request.messages.clone();
        validate_openai_messages(&request).unwrap();
        let session = SessionId::new("s");
        let payload = provider.build_payload(&request, &session);
        assert_eq!(
            payload["messages"],
            json!([
                {"role": "tool", "tool_call_id": "c1", "content": "[image result]"},
                {"role": "tool", "tool_call_id": "c2", "content": "text only"},
                {"role": "tool", "tool_call_id": "c3", "content": "between images"},
                {"role": "tool", "tool_call_id": "c4", "content": "first\n\nlast"},
                {"role": "user", "content": [
                    {"type": "text", "text": "Images from tool call c1:"},
                    {"type": "image_url", "image_url": {"url": "https://example.test/1.png"}},
                    {"type": "text", "text": "Images from tool call c4:"},
                    {"type": "image_url", "image_url": {
                        "url": "data:image/png;base64,AAAA", "detail": "high",
                    }},
                    {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,BBBB"}},
                ]},
                {"role": "assistant", "content": "next run"},
                {"role": "tool", "tool_call_id": "c5", "content": "[image result]"},
                {"role": "user", "content": [
                    {"type": "text", "text": "Images from tool call c5:"},
                    {"type": "image_url", "image_url": {
                        "url": "https://example.test/5.png", "detail": "low",
                    }},
                ]},
            ])
        );
        assert_eq!(request.messages, canonical);
        assert_eq!(
            serde_json::to_vec(&payload).unwrap(),
            serde_json::to_vec(&provider.build_payload(&request, &session)).unwrap()
        );
    }

    #[test]
    fn text_only_tool_results_keep_legacy_request_bytes() {
        use agent_runtime_core::content::ToolCall;

        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let call = |id: &str| {
            ContentPart::ToolCall(ToolCall {
                id: ToolCallId::new(id),
                name: "lookup".into(),
                arguments: json!({}),
            })
        };
        let result = |id: &str, content| {
            ContentPart::ToolResult(ToolResultBlock {
                call_id: ToolCallId::new(id),
                name: "lookup".into(),
                content,
                is_error: false,
            })
        };
        let request = ProviderRequest::new(
            ModelId::new("gpt-x"),
            vec![
                Message::system("system"),
                Message::user("look up three things"),
                Message::assistant(vec![
                    ContentPart::text("checking"),
                    call("c1"),
                    call("c2"),
                    call("c3"),
                ]),
                Message {
                    role: Role::Tool,
                    content: vec![result("c1", vec![ContentPart::text("one")])],
                },
                Message {
                    role: Role::Tool,
                    content: vec![
                        result(
                            "c2",
                            vec![
                                ContentPart::text(""),
                                ContentPart::text("two"),
                                ContentPart::text(""),
                                ContentPart::text("three"),
                            ],
                        ),
                        result("c3", vec![]),
                    ],
                },
                Message::assistant(vec![ContentPart::text("done")]),
            ],
        );
        validate_openai_messages(&request).unwrap();
        // Complete payload bytes from the text-only serializer, including its
        // newline joining and empty-result behavior.
        let legacy = concat!(
            r#"{"messages":[{"content":"system","role":"system"},"#,
            r#"{"content":"look up three things","role":"user"},"#,
            r#"{"content":"checking","role":"assistant","tool_calls":["#,
            r#"{"function":{"arguments":"{}","name":"lookup"},"id":"c1","type":"function"},"#,
            r#"{"function":{"arguments":"{}","name":"lookup"},"id":"c2","type":"function"},"#,
            r#"{"function":{"arguments":"{}","name":"lookup"},"id":"c3","type":"function"}]},"#,
            r#"{"content":"one","role":"tool","tool_call_id":"c1"},"#,
            r#"{"content":"\ntwo\n\nthree","role":"tool","tool_call_id":"c2"},"#,
            r#"{"content":"","role":"tool","tool_call_id":"c3"},"#,
            r#"{"content":"done","role":"assistant"}],"#,
            r#""model":"gpt-x","prompt_cache_key":"s","stream":true,"stream_options":{"include_usage":true}}"#,
        );
        assert_eq!(
            serde_json::to_vec(&provider.build_payload(&request, &SessionId::new("s"))).unwrap(),
            legacy.as_bytes()
        );
    }

    #[tokio::test]
    async fn tool_result_reasoning_is_rejected_before_transport() {
        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let request = ProviderRequest::new(
            ModelId::new("gpt-x"),
            vec![Message::tool_result(ToolResultBlock {
                call_id: ToolCallId::new("call-1"),
                name: "vision".into(),
                content: vec![ContentPart::Reasoning {
                    text: "unsupported".into(),
                    redacted: false,
                    signature: None,
                    producer: None,
                }],
                is_error: false,
            })],
        );
        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("unsupported tool-result content must fail closed");
        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert!(provider.transport().requests().is_empty());
    }

    #[test]
    fn an_empty_assistant_message_never_reaches_the_wire() {
        // The request projection omits reasoning that cannot be replayed
        // without removing the message, so a reasoning-only assistant turn
        // arrives here empty and must not be sent as a blank assistant line.
        let msg = Message::assistant(Vec::new());

        assert!(to_openai_messages(&msg).is_empty());
    }

    #[test]
    fn assistant_without_reasoning_has_no_reasoning_content_key() {
        let msg = Message::assistant(vec![ContentPart::text("plain answer")]);
        let wire = to_openai_messages(&msg);

        assert_eq!(wire.len(), 1);
        assert!(wire[0].get("reasoning_content").is_none());
        assert_eq!(wire[0]["content"], "plain answer");
    }

    #[test]
    fn a_prompt_cache_key_is_stable_across_turns_and_distinct_across_sessions() {
        // The cache key decides which partition a prefix lands in. Keying by
        // request would put every turn of one conversation in a different
        // partition and waste the stable prefix entirely.
        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt"), vec![Message::user("hi")]);

        let first = p.build_payload(&req, &SessionId::new("session-a"));
        let second = p.build_payload(&req, &SessionId::new("session-a"));
        let other = p.build_payload(&req, &SessionId::new("session-b"));

        assert_eq!(first["prompt_cache_key"], "session-a");
        assert_eq!(first["prompt_cache_key"], second["prompt_cache_key"]);
        assert_ne!(first["prompt_cache_key"], other["prompt_cache_key"]);
    }

    fn cache_identity(route: &str, prefix: &str) -> CacheIdentity {
        CacheIdentity::builder(
            "openai",
            ModelId::new("gpt-x"),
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
        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let first_identity = cache_identity("route-a", "stable-v1");
        let changed_prefix_identity = cache_identity("route-a", "stable-v2");
        let isolated_identity = cache_identity("route-b", "stable-v1");

        let first = provider.build_payload(
            &ProviderRequest::new(ModelId::new("gpt-x"), vec![])
                .with_cache_identity(first_identity.clone()),
            &SessionId::new("session-a"),
        );
        let changed_prefix = provider.build_payload(
            &ProviderRequest::new(ModelId::new("gpt-x"), vec![])
                .with_cache_identity(changed_prefix_identity.clone()),
            &SessionId::new("session-a"),
        );
        let isolated = provider.build_payload(
            &ProviderRequest::new(ModelId::new("gpt-x"), vec![])
                .with_cache_identity(isolated_identity),
            &SessionId::new("session-b"),
        );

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

    #[test]
    fn an_adapter_without_a_prompt_cache_sends_no_key() {
        let mut cfg = OpenAiConfig::new("http://x/v1", "gpt-x");
        cfg.capabilities.prompt_cache = PromptCacheControl::None;
        let p = OpenAiProvider::new(ReplayTransport::new(vec![]), cfg);
        let req = ProviderRequest::new(ModelId::new("gpt"), vec![Message::user("hi")]);
        assert!(
            p.build_payload(&req, &SessionId::new("s"))
                .get("prompt_cache_key")
                .is_none()
        );
    }

    #[test]
    fn explicit_prompt_cache_is_normalized_to_implicit_until_wire_support_is_gated() {
        let provider = OpenAiProvider::new(
            ReplayTransport::new(vec![]),
            OpenAiConfig::new("http://x/v1", "gpt-x")
                .with_prompt_cache(PromptCacheControl::Explicit { max_breakpoints: 4 }),
        );
        let capabilities = provider
            .capabilities(&ModelId::new("gpt-x"))
            .expect("configured model capabilities");
        assert_eq!(capabilities.prompt_cache, PromptCacheControl::Implicit);
        assert_eq!(
            capabilities.cache_contract().behavior,
            ProviderCacheBehavior::ImplicitPrefix
        );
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
    fn a_kept_note_renders_the_same_message_closing_and_in_history() {
        let (closing, kept) = kept_note_requests();
        let first: Vec<Value> = closing.iter().flat_map(to_openai_messages).collect();
        let second: Vec<Value> = kept.iter().flat_map(to_openai_messages).collect();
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
        let mut config = OpenAiConfig::new("http://x/v1", "gpt-x");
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
        let provider = OpenAiProvider::new(ReplayTransport::new(vec![]), config);
        let capabilities = provider
            .capabilities(&ModelId::new("gpt-x"))
            .expect("configured model capabilities");
        assert_eq!(capabilities.prompt_cache, PromptCacheControl::Implicit);
        let contract = capabilities.cache_contract();
        assert_eq!(contract.behavior, ProviderCacheBehavior::ImplicitPrefix);
        assert_eq!(contract.key_revision, None);
        assert_eq!(contract.retention, CacheRetentionContract::default());
        assert_eq!(contract.trailing_system, TrailingSystemPlacement::InPlace);
        let payload = provider.build_payload(
            &ProviderRequest::new(ModelId::new("gpt-x"), vec![]),
            &SessionId::new("session-a"),
        );
        assert_eq!(payload["prompt_cache_key"], "session-a");
    }

    #[test]
    fn normalized_unsupported_contract_overrides_conflicting_legacy_field() {
        let mut config = OpenAiConfig::new("http://x/v1", "gpt-x");
        config.capabilities.prompt_cache = PromptCacheControl::Explicit { max_breakpoints: 4 };
        config.capabilities.cache_contract = Some(ProviderCacheContract::default());
        let provider = OpenAiProvider::new(ReplayTransport::new(vec![]), config);
        let capabilities = provider
            .capabilities(&ModelId::new("gpt-x"))
            .expect("configured model capabilities");
        assert_eq!(capabilities.prompt_cache, PromptCacheControl::None);
        assert_eq!(
            capabilities.cache_contract().behavior,
            ProviderCacheBehavior::Unsupported
        );
        let payload = provider.build_payload(
            &ProviderRequest::new(ModelId::new("gpt-x"), vec![]),
            &SessionId::new("session-a"),
        );
        assert!(payload.get("prompt_cache_key").is_none());
    }

    #[tokio::test]
    async fn tool_call_fragments_are_streamed() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",",
            "\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"p\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
            "\"function\":{\"arguments\":\"1}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let p = OpenAiProvider::new(
            ReplayTransport::new(vec![sse]),
            OpenAiConfig::new("http://x/v1", "gpt-x"),
        );
        let req = ProviderRequest::new(ModelId::new("gpt-x"), vec![]);
        let events = collect(p.stream(req, ctx()).await.unwrap()).await;
        let frags: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, ProviderStreamEvent::ToolCallDelta { .. }))
            .collect();
        assert_eq!(frags.len(), 2);
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderStreamEvent::Finish {
                reason: FinishReason::ToolCalls
            }
        )));
    }

    #[test]
    fn openai_config_presets_and_fluent_builders() {
        let cfg = OpenAiConfig::openrouter("anthropic/claude-3.7-sonnet")
            .with_api_key(Secret::new("test-key"))
            .with_prompt_cache(PromptCacheControl::None);

        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.model.as_str(), "anthropic/claude-3.7-sonnet");
        assert_eq!(cfg.api_key.as_ref().map(|s| s.expose()), Some("test-key"));
        assert_eq!(cfg.capabilities.prompt_cache, PromptCacheControl::None);
        assert!(cfg.extra_headers.contains(&(
            "HTTP-Referer".to_string(),
            "https://opencode.ai/".to_string()
        )));
        assert!(
            cfg.extra_headers
                .contains(&("X-Title".to_string(), "opencode".to_string()))
        );

        assert_eq!(
            OpenAiConfig::openai("gpt-4o").base_url,
            "https://api.openai.com/v1"
        );
        assert_eq!(
            OpenAiConfig::groq("llama3").base_url,
            "https://api.groq.com/openai/v1"
        );
        assert_eq!(
            OpenAiConfig::deepseek("deepseek-chat").base_url,
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            OpenAiConfig::deepinfra("meta-llama/Llama-3-70b-instruct").base_url,
            "https://api.deepinfra.com/v1/openai"
        );
        assert_eq!(
            OpenAiConfig::togetherai("mistralai/Mixtral-8x7B-Instruct-v0.1").base_url,
            "https://api.together.xyz/v1"
        );
        assert_eq!(
            OpenAiConfig::fireworks("accounts/fireworks/models/llama-v3-70b-instruct").base_url,
            "https://api.fireworks.ai/inference/v1"
        );
        assert_eq!(
            OpenAiConfig::cerebras("llama3.1-70b").base_url,
            "https://api.cerebras.ai/v1"
        );
        assert_eq!(
            OpenAiConfig::perplexity("sonar").base_url,
            "https://api.perplexity.ai"
        );
        assert_eq!(
            OpenAiConfig::mistral("mistral-large-latest").base_url,
            "https://api.mistral.ai/v1"
        );
        assert_eq!(
            OpenAiConfig::baseten("model-id").base_url,
            "https://inference.baseten.co/v1"
        );
        assert_eq!(
            OpenAiConfig::nvidia("nvidia/llama-3.1-nemotron-70b-instruct").base_url,
            "https://integrate.api.nvidia.com/v1"
        );
        assert_eq!(
            OpenAiConfig::kilo("kilo-model").base_url,
            "https://api.kilo.ai/api/gateway"
        );
        assert_eq!(
            OpenAiConfig::zenmux("zen-model").base_url,
            "https://zenmux.ai/api/v1"
        );
        assert_eq!(
            OpenAiConfig::llmgateway("llm-model").base_url,
            "https://api.llmgateway.io/v1"
        );

        let cf_gateway = OpenAiConfig::cloudflare_ai_gateway("acc123", "gw456", "model");
        assert_eq!(
            cf_gateway.base_url,
            "https://gateway.ai.cloudflare.com/v1/acc123/gw456/compat"
        );

        let cf_workers =
            OpenAiConfig::cloudflare_workers_ai("acc123", "@cf/meta/llama-3-8b-instruct");
        assert_eq!(
            cf_workers.base_url,
            "https://api.cloudflare.com/client/v4/accounts/acc123/ai/v1"
        );

        let azure = OpenAiConfig::azure("my-resource", "gpt-4o");
        assert_eq!(
            azure.base_url,
            "https://my-resource.openai.azure.com/openai/v1"
        );
    }
    #[tokio::test]
    async fn hosted_search_is_rejected_before_chat_completions_transport() {
        use agent_runtime_core::provider::HostedTool;
        let mut config = OpenAiConfig::new("https://example.test/v1", "glm");
        config.capabilities.hosted_web_search = true;
        let provider = OpenAiProvider::new(ReplayTransport::new(vec![]), config);
        assert!(
            !provider
                .capabilities(&ModelId::new("glm"))
                .unwrap()
                .hosted_web_search
        );
        let request = ProviderRequest::new(ModelId::new("glm"), vec![Message::user("search")]);
        assert!(
            provider
                .build_payload(&request, &SessionId::new("s"))
                .get("tools")
                .is_none()
        );
        let error = provider
            .stream(
                request.with_hosted_tools(vec![HostedTool::WebSearch { max_uses: None }]),
                ctx(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind, ProviderErrorKind::Unsupported);
        assert!(provider.transport().requests().is_empty());
    }
}
