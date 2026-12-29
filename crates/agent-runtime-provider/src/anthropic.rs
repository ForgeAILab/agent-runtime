//! A configurable Anthropic Messages API provider adapter.
//!
//! Mirrors the structure of [`super::openai`]: request building and SSE
//! normalization map the Anthropic Messages streaming protocol onto the
//! neutral [`ProviderStreamEvent`] vocabulary, and all network I/O goes
//! through the injected [`HttpTransport`], so the adapter is fully
//! offline-testable.
//!
//! Multimodal user content is first-class: [`ContentPart::Image`] parts
//! render as Anthropic `image` blocks — a `data:` URI is split into its
//! `media_type` and base64 payload (the Messages API does not accept data
//! URIs), while `http(s)` URLs use the `url` source form. Images inside tool
//! results are forwarded the same way.
//!
//! Thinking round-trips faithfully: a `signature_delta` frame is forwarded as
//! a text-less [`ProviderStreamEvent::ReasoningDelta`] carrying the optional
//! signature, which the runtime attaches to the assembled
//! [`ContentPart::Reasoning`] — so signed thinking blocks replay verbatim,
//! and redacted thinking replays as `redacted_thinking`. An *unsigned*
//! reasoning part is omitted on replay, because Anthropic rejects thinking
//! blocks without their integrity signature.
//!
//! System placement: `Role::System` messages before the first conversation
//! message are folded, in order, into the top-level `system` field. Every
//! later run stays where it stands (see `place_system_run`): a mid-conversation
//! `system` message after a user or tool-result message on models that accept
//! one, `<system-reminder>` text blocks of that user message otherwise, and a
//! user message of `<system-reminder>` blocks after an assistant message, since
//! current models reject a request that ends with an assistant message
//! (prefill). The cache contract declares this
//! ([`TrailingSystemPlacement::InPlace`]) so the planner keeps the history
//! marker when such a note changes.

use std::collections::BTreeMap;
use std::fmt;
use std::future::pending;
use std::time::Duration;

use async_stream::stream;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use agent_runtime_core::clock::{Deadline, SystemClock};
use agent_runtime_core::content::{ContentPart, Message, Role};
use agent_runtime_core::provider::{
    Capabilities, FinishReason, HostedTool, ModelDescriptor, ModelId, PromptCacheControl, Provider,
    ProviderCacheBehavior, ProviderCacheContract, ProviderCallContext, ProviderError,
    ProviderErrorKind, ProviderRequest, ProviderStream, ProviderStreamEvent, ReasoningConfig,
    ToolChoice, TrailingSystemPlacement,
};
use agent_runtime_core::store::Secret;
use agent_runtime_core::usage::{CounterKind, UsageDelta};

use super::error_redaction::{self, RequestCredentials};
use super::ratelimit;
use super::transport::{HttpRequest, HttpTransport};

/// The Messages API version header sent with every request.
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";

/// The output ceiling used when neither the request nor the model's
/// capabilities name one. The Messages API requires `max_tokens`.
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 4096;

/// The beta required for thinking block-binding controls.
const THINKING_BLOCK_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// How to handle a thinking block bound to a different conversation prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingBlockBinding {
    /// Reject the request when a thinking block's conversation prefix differs.
    Error,
    /// Drop a thinking block whose conversation prefix differs.
    DropBlock,
}

/// Configuration for an [`AnthropicProvider`].
pub struct AnthropicConfig {
    /// The API base URL (e.g. `https://api.anthropic.com/v1`).
    pub base_url: String,
    /// The model served by this adapter.
    pub model: ModelId,
    /// The model's capabilities.
    pub capabilities: Capabilities,
    /// The API key, sent as `x-api-key` when present.
    pub api_key: Option<Secret>,
    /// Additional headers to send with every request (e.g. beta flags).
    /// Beta values are merged into one header, preserving first-seen order.
    pub extra_headers: Vec<(String, String)>,
    /// Optional prefix-mismatch behavior, applied only when thinking is configured.
    pub thinking_block_binding: Option<ThinkingBlockBinding>,
    /// Whether the model accepts `system`-role messages inside `messages`.
    /// `None` infers it from the model id; see
    /// [`AnthropicConfig::with_mid_conversation_system`].
    pub mid_conversation_system: Option<bool>,
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names = self
            .extra_headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        f.debug_struct("AnthropicConfig")
            .field(
                "base_url",
                &super::error_redaction::url_for_debug(&self.base_url),
            )
            .field("model", &self.model)
            .field("capabilities", &self.capabilities)
            .field("api_key_configured", &self.api_key.is_some())
            .field("extra_header_names", &header_names)
            .field("thinking_block_binding", &self.thinking_block_binding)
            .field("mid_conversation_system", &self.mid_conversation_system)
            .finish()
    }
}

impl AnthropicConfig {
    /// A config for `model` at `base_url` with basic streaming capabilities.
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: ModelId::new(model),
            capabilities: Capabilities {
                hosted_web_search: true,
                // Anthropic caches only what the request explicitly marks, and
                // allows four breakpoints per request.
                cache: true,
                prompt_cache: PromptCacheControl::Explicit { max_breakpoints: 4 },
                ..Capabilities::basic_streaming()
            },
            api_key: None,
            extra_headers: Vec::new(),
            thinking_block_binding: None,
            mid_conversation_system: None,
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

    /// Adds the standard interleaved-thinking and fine-grained tool streaming betas.
    pub fn with_interleaved_thinking(self) -> Self {
        self.with_extra_header(
            "anthropic-beta",
            "interleaved-thinking-2025-05-14,fine-grained-tool-streaming-2025-05-14",
        )
    }

    /// Sets the thinking block prefix-mismatch behavior.
    ///
    /// Adds the block-binding control and its beta to requests with an
    /// explicit reasoning effort or token budget, and to requests for a model
    /// that thinks by default (as `thinking: {"type": "adaptive"}`) unless
    /// they force a tool choice. The default is unset.
    pub fn with_thinking_block_binding(mut self, behavior: ThinkingBlockBinding) -> Self {
        self.thinking_block_binding = Some(behavior);
        self
    }

    /// Says whether the model accepts `system`-role messages inside
    /// `messages`, overriding the inference from the model id. A closing
    /// system note renders as such a message when accepted, and as
    /// `<system-reminder>` text in the preceding user message otherwise.
    pub fn with_mid_conversation_system(mut self, accepted: bool) -> Self {
        self.mid_conversation_system = Some(accepted);
        self
    }

    /// Preset config for Anthropic (`https://api.anthropic.com/v1`).
    pub fn anthropic(model: impl Into<String>) -> Self {
        Self::new(crate::vendors::ANTHROPIC.base_url, model)
    }

    fn accepts_mid_conversation_system(&self) -> bool {
        self.mid_conversation_system
            .unwrap_or_else(|| model_accepts_mid_conversation_system(self.model.as_str()))
    }

    /// Whether `request` carries the block-binding control. It lives inside
    /// `thinking`, so it needs either the request's own reasoning control or
    /// a model that thinks when `thinking` is omitted, where an explicit
    /// adaptive declaration is the same request. Forced tool choice keeps the
    /// field absent, as it always has been.
    fn binds_thinking_blocks(&self, request: &ProviderRequest) -> bool {
        if self.thinking_block_binding.is_none() {
            return false;
        }
        let controlled = request
            .reasoning
            .as_ref()
            .is_some_and(ReasoningConfig::is_controlling);
        controlled || self.binds_default_thinking(request)
    }

    fn binds_default_thinking(&self, request: &ProviderRequest) -> bool {
        self.thinking_block_binding.is_some()
            && !request
                .reasoning
                .as_ref()
                .is_some_and(ReasoningConfig::is_controlling)
            && matches!(request.tool_choice, ToolChoice::Auto | ToolChoice::None)
            && model_thinks_by_default(self.model.as_str())
    }
}

/// Models that think adaptively when `thinking` is omitted and accept an
/// explicit `{"type": "adaptive"}` as the same request. Every model that runs
/// the preserved-thinking check is among them.
fn model_thinks_by_default(model: &str) -> bool {
    const FAMILIES: &[&str] = &[
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-haiku-5-5",
        "claude-fable-5",
        "claude-mythos-5",
    ];
    model
        .find("claude-")
        .map(|start| &model[start..])
        .is_some_and(|id| FAMILIES.iter().any(|family| id.starts_with(family)))
}

/// Models documented to accept mid-conversation `system` messages without a
/// beta header. Sonnet 5 and earlier models return a 400 for them.
fn model_accepts_mid_conversation_system(model: &str) -> bool {
    const FAMILIES: &[&str] = &[
        "claude-opus-5",
        "claude-opus-4-8",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
    ];
    model
        .find("claude-")
        .map(|start| &model[start..])
        .is_some_and(|id| FAMILIES.iter().any(|family| id.starts_with(family)))
}

/// Renders one run of in-place system messages after the wire messages so
/// far. `next` is the role of the canonical message that follows the run, or
/// `None` when the run closes the request; the form depends only on the
/// neighbours, so a note that closed one request renders the same bytes when
/// the response follows it on the next.
///
/// - After a user message (tool results included), when the model accepts
///   mid-conversation system messages and an assistant message or nothing
///   follows: one `system` message.
/// - After a user message otherwise: `<system-reminder>` blocks appended to
///   that message.
/// - After an assistant message whose tool use the next message answers: the
///   reminders follow those tool results, which must come first.
/// - Otherwise (after an assistant message, or first): a user message of
///   `<system-reminder>` blocks, since a request may not end with an
///   assistant message and a system message must follow a user one.
fn place_system_run(
    messages: &mut Vec<Value>,
    run: Vec<String>,
    next: Option<Role>,
    accepts_system: bool,
    deferred: &mut Vec<String>,
) {
    match messages.last_mut() {
        Some(previous) if previous["role"] == "user" => {
            if accepts_system && matches!(next, None | Some(Role::Assistant)) {
                // The documented form is plain-string content.
                messages.push(json!({"role": "system", "content": run.join("\n\n")}));
            } else {
                append_reminders(previous, &run);
            }
        }
        Some(previous)
            if previous["role"] == "assistant"
                && next == Some(Role::Tool)
                && previous["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| block["type"] == "tool_use")
                }) =>
        {
            deferred.extend(run);
        }
        _ => {
            let reminders: Vec<Value> = run.iter().map(|text| system_reminder(text)).collect();
            messages.push(json!({"role": "user", "content": reminders}));
        }
    }
}

/// Appends `<system-reminder>` blocks to a user wire message.
fn append_reminders(message: &mut Value, run: &[String]) {
    if let Some(text) = message
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        message["content"] = json!([{"type": "text", "text": text}]);
    }
    if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
        blocks.extend(run.iter().map(|text| system_reminder(text)));
    }
}

/// Wraps a system note that must travel inside a user message.
fn system_reminder(text: &str) -> Value {
    json!({
        "type": "text",
        "text": format!("<system-reminder>\n{text}\n</system-reminder>"),
    })
}

/// The normalized provider contract owns Anthropic marker behavior. The
/// Messages adapter can place an explicit ephemeral breakpoint, but it has no
/// provider routing key, addressable resource companion, or synthetic
/// maintenance/conformance lane. Clear those claims before capabilities cross
/// the adapter boundary so a host cannot plan an operation the wire shape
/// cannot represent.
fn normalize_cache_capabilities(capabilities: &mut Capabilities) {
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
    contract.maintenance.clear();
    contract.resource_operations.clear();
    contract.conformance = None;
    contract.evidence.resource_operations = false;
    contract.evidence.cache_scoped_errors = false;
    contract.evidence.stream &= capabilities.cache;
    // `build_payload` keeps a closing system run after the history.
    contract.trailing_system = TrailingSystemPlacement::InPlace;
    match behavior {
        ProviderCacheBehavior::Unsupported => {
            contract.behavior = ProviderCacheBehavior::Unsupported;
            capabilities.prompt_cache = PromptCacheControl::None;
        }
        ProviderCacheBehavior::ImplicitPrefix => {
            contract.behavior = ProviderCacheBehavior::ImplicitPrefix;
            capabilities.prompt_cache = PromptCacheControl::Implicit;
        }
        ProviderCacheBehavior::ExplicitBreakpoint { max_breakpoints } => {
            contract.behavior = ProviderCacheBehavior::ExplicitBreakpoint { max_breakpoints };
            capabilities.prompt_cache = PromptCacheControl::Explicit { max_breakpoints };
        }
        // Anthropic's Messages API has no explicit-resource wire operation;
        // do not silently downgrade a host resource identity to a marker.
        ProviderCacheBehavior::ExplicitResource => {
            contract.behavior = ProviderCacheBehavior::Unsupported;
            capabilities.prompt_cache = PromptCacheControl::None;
        }
    }
    capabilities.cache_contract = Some(contract);
    capabilities.normalize_cache_contract();
}

/// The context planner counts canonical content, while this adapter has a
/// deliberately narrower replay shape. If an authoritative boundary is
/// present, silently dropping any counted content would make the marker and
/// expected read describe bytes that never reached Anthropic. Reject the
/// request before transport I/O instead of emitting misleading evidence.
fn validate_cacheable_messages(request: &ProviderRequest) -> Result<(), ProviderError> {
    let Some(boundary) = request.cache_boundary else {
        return Ok(());
    };
    if !boundary.has_stable_prefix() {
        return Ok(());
    }
    if boundary.stable_tool_count as usize > request.tools.len() {
        return Err(ProviderError::new(
            ProviderErrorKind::BadRequest,
            "Anthropic cache boundary exceeds the rendered tool lane",
        ));
    }
    let expected_system = boundary.stable_system_block_count as usize;
    let expected_messages = boundary.stable_message_count as usize;
    let mut seen_system = 0usize;
    let mut seen_messages = 0usize;
    for message in &request.messages {
        // Consume source lanes by canonical order before asking whether the
        // selected message renders. This is deliberate: an empty or
        // unsupported stable message still occupies the planner's canonical
        // position and must fail closed; it must never be skipped so a later
        // changing message can inherit the marker.
        let stable = match message.role {
            Role::System => {
                let stable = seen_system < expected_system;
                seen_system = seen_system.saturating_add(1);
                stable
            }
            _ => {
                let stable = seen_messages < expected_messages;
                seen_messages = seen_messages.saturating_add(1);
                stable
            }
        };
        if stable && !anthropic_message_is_representable(message) {
            return Err(ProviderError::new(
                ProviderErrorKind::BadRequest,
                "Anthropic cache boundary includes content this adapter cannot represent",
            ));
        }
    }
    if seen_system < expected_system || seen_messages < expected_messages {
        return Err(ProviderError::new(
            ProviderErrorKind::BadRequest,
            "Anthropic cache boundary exceeds representable message lanes",
        ));
    }
    Ok(())
}

fn anthropic_message_is_representable(message: &Message) -> bool {
    let parts_representable = message.content.iter().all(|part| match message.role {
        Role::System => matches!(part, ContentPart::Text { .. }),
        Role::User => matches!(part, ContentPart::Text { .. } | ContentPart::Image { .. }),
        Role::Assistant => matches!(
            part,
            ContentPart::Text { .. }
                | ContentPart::ToolCall(_)
                | ContentPart::Reasoning { redacted: true, .. }
                | ContentPart::Reasoning {
                    redacted: false,
                    signature: Some(_),
                    ..
                }
        ),
        Role::Tool => matches!(
            part,
            ContentPart::ToolResult(result)
                if result.content.iter().all(|nested| {
                    matches!(nested, ContentPart::Text { .. } | ContentPart::Image { .. })
                })
        ),
    });
    if !parts_representable {
        return false;
    }
    match message.role {
        Role::System => !message.joined_text().trim().is_empty(),
        // `to_anthropic_message` is the authoritative rendered projection.
        // It returns `None` for empty messages and for messages whose content
        // is entirely elided by this adapter.
        _ => to_anthropic_message(message).is_some(),
    }
}

/// A provider over the Anthropic Messages streaming API.
#[derive(Debug)]
pub struct AnthropicProvider<T: HttpTransport> {
    transport: T,
    config: AnthropicConfig,
}

impl<T: HttpTransport> AnthropicProvider<T> {
    /// Builds an adapter over `transport` with `config`.
    pub fn new(transport: T, config: AnthropicConfig) -> Self {
        let mut config = config;
        normalize_cache_capabilities(&mut config.capabilities);
        Self { transport, config }
    }

    /// The underlying transport, for tests that inspect recorded requests.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    fn build_payload(&self, request: &ProviderRequest) -> Result<Value, ProviderError> {
        let tool_names = super::tool_names::ToolNames::new(request);
        let wire_request = tool_names.project(request);
        let request = wire_request.as_ref();
        if request.model != self.config.model {
            return Err(ProviderError::new(
                ProviderErrorKind::BadRequest,
                "Anthropic request model does not match adapter model",
            ));
        }
        request
            .validate_cache_identity()
            .map_err(|error| ProviderError::new(ProviderErrorKind::BadRequest, error))?;
        if !request.hosted_tools.is_empty() && !self.config.capabilities.hosted_web_search {
            return Err(ProviderError::new(
                ProviderErrorKind::Unsupported,
                "hosted web search is unsupported by this model",
            ));
        }
        validate_cacheable_messages(request)?;
        validate_images(&request.messages)?;
        let mut system_parts: Vec<String> = Vec::new();
        // System messages after the first conversation message stay where
        // they stand (the contract declares `InPlace`): a changing note never
        // rewrites the prompt ahead of the history, and a note that closed one
        // request renders the same bytes where it sits on the next.
        let first_conversation = request
            .messages
            .iter()
            .position(|message| message.role != Role::System);
        let accepts_system = self.config.accepts_mid_conversation_system();
        let mut run: Vec<String> = Vec::new();
        let mut deferred: Vec<String> = Vec::new();
        let mut in_place_count = 0usize;
        let mut messages = Vec::new();
        // The wire index of each canonical non-system message, for markers.
        let mut canonical_wire: Vec<Option<usize>> = Vec::new();
        let ephemeral_canonical_limit = request
            .cache_boundary
            .map_or(0, |boundary| boundary.ephemeral_message_count as usize);
        let mut canonical_non_system_seen = 0usize;
        let mut rolling_wire_end = 0usize;
        for (index, msg) in request.messages.iter().enumerate() {
            if msg.role == Role::System {
                let text = msg.joined_text();
                if !text.trim().is_empty() {
                    if first_conversation.is_some_and(|first| index > first) {
                        in_place_count += 1;
                        run.push(text);
                    } else {
                        system_parts.push(text);
                    }
                }
                continue;
            }
            if !run.is_empty() {
                place_system_run(
                    &mut messages,
                    std::mem::take(&mut run),
                    Some(msg.role),
                    accepts_system,
                    &mut deferred,
                );
            }
            let within_ephemeral = canonical_non_system_seen < ephemeral_canonical_limit;
            canonical_non_system_seen += 1;
            if let Some(mut wire) = to_anthropic_message(msg) {
                if !deferred.is_empty() && wire["role"] == "user" {
                    append_reminders(&mut wire, &std::mem::take(&mut deferred));
                }
                messages.push(wire);
                canonical_wire.push(Some(messages.len() - 1));
                if within_ephemeral {
                    rolling_wire_end = messages.len();
                }
            } else {
                canonical_wire.push(None);
            }
        }
        // What is left closes the request; it is placed after the markers.
        let mut tail_parts = std::mem::take(&mut deferred);
        tail_parts.append(&mut run);

        let max_tokens = request
            .max_output_tokens
            .or(self.config.capabilities.max_output_tokens)
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        let mut payload = json!({
            "model": self.config.model.as_str(),
            "stream": true,
            "max_tokens": max_tokens,
            "messages": messages,
        });
        let obj = payload.as_object_mut().expect("payload is an object");

        // Anthropic caches everything up to and including a marked block, and
        // serializes tools before system before messages. A current planner
        // supplies an exact count-only boundary, so the primary marker lands on
        // the last stable item in that order. When the contract permits a
        // second breakpoint and the planner supplies an active-turn rolling
        // ephemeral conversation boundary, a second marker lands on the latest
        // markable conversation message ahead of any changing TailContext.
        let max_breakpoints = match self.config.capabilities.cache_contract().behavior {
            agent_runtime_core::provider::ProviderCacheBehavior::ExplicitBreakpoint {
                max_breakpoints,
            } => max_breakpoints,
            _ => 0,
        };
        let can_mark = max_breakpoints > 0;
        let breakpoint = json!({"type": "ephemeral"});

        let mut tools: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                })
            })
            .collect();
        for tool in &request.hosted_tools {
            match tool {
                HostedTool::WebSearch { max_uses } => {
                    let mut tool = json!({"type": "web_search_20250305", "name": "web_search"});
                    if let Some(max_uses) = max_uses {
                        tool["max_uses"] = json!(max_uses);
                    }
                    tools.push(tool);
                }
                _ => {
                    return Err(ProviderError::new(
                        ProviderErrorKind::Unsupported,
                        "unsupported hosted tool",
                    ));
                }
            }
        }
        // Only the stable prefix needs a complete wire projection for its
        // marker. A changing tail may intentionally contain content this
        // adapter omits; that omission must not move the marker off the
        // already-validated stable message.
        let stable_count = request
            .cache_boundary
            .map_or(0, |boundary| boundary.stable_message_count as usize);
        let message_lane_complete = canonical_wire
            .get(..stable_count)
            .is_some_and(|stable| stable.iter().all(Option::is_some));
        let stable_wire_index = stable_count
            .checked_sub(1)
            .and_then(|index| canonical_wire.get(index).copied().flatten());
        let system_lane_complete = request
            .messages
            .iter()
            .filter(|message| {
                message.role == Role::System && !message.joined_text().trim().is_empty()
            })
            .count()
            == system_parts.len() + in_place_count;

        if let Some(boundary) = request.cache_boundary {
            let mut marked = false;
            if can_mark && boundary.has_stable_prefix() {
                // The Anthropic wire order is tools -> system -> messages;
                // the last non-empty lane is therefore the exact marker
                // target. Counts are planner-owned and contain no content.
                if boundary.stable_message_count > 0 && message_lane_complete {
                    if let Some(message) =
                        stable_wire_index.and_then(|index| messages.get_mut(index))
                    {
                        mark_message(message);
                        marked = true;
                    }
                } else if boundary.stable_message_count == 0
                    && boundary.stable_system_block_count > 0
                    && system_lane_complete
                {
                    let index = boundary.stable_system_block_count as usize - 1;
                    if index < system_parts.len() {
                        marked = true;
                    }
                } else if boundary.stable_tool_count > 0 {
                    let index = boundary.stable_tool_count as usize - 1;
                    if let Some(tool) = tools.get_mut(index) {
                        tool["cache_control"] = breakpoint.clone();
                        marked = true;
                    }
                }
            }

            if !system_parts.is_empty() {
                let blocks: Vec<Value> = system_parts
                    .into_iter()
                    .enumerate()
                    .map(|(index, text)| {
                        let mut block = json!({"type": "text", "text": text});
                        if can_mark
                            && boundary.stable_message_count == 0
                            && boundary.stable_system_block_count > 0
                            && system_lane_complete
                            && index == boundary.stable_system_block_count as usize - 1
                            && marked
                        {
                            block["cache_control"] = breakpoint.clone();
                        }
                        block
                    })
                    .collect();
                obj.insert("system".into(), Value::Array(blocks));
            }
            // Place a second rolling ephemeral breakpoint on the latest
            // markable active-turn conversation message (strictly ahead of any
            // TailContext/NoCache tail) when the contract provides breakpoint
            // headroom. This keeps intra-turn tool loops cached across steps
            // while preserving the primary stable-prefix breakpoint.
            let stable_wire_end = stable_wire_index.map_or(0, |index| index + 1);
            if max_breakpoints >= 2
                && marked
                && boundary.ephemeral_message_count > boundary.stable_message_count
                && rolling_wire_end > stable_wire_end
            {
                let end = rolling_wire_end.min(messages.len());
                for message in messages[stable_wire_end..end].iter_mut().rev() {
                    // A mid-conversation system message is never marked.
                    if message["role"] != "system" && mark_message(message) {
                        break;
                    }
                }
            }
        } else {
            let marks = can_mark
                && request
                    .cache_identity
                    .as_ref()
                    .is_none_or(|identity| identity.has_stable_prefix());
            if !request.tools.is_empty() {
                // Legacy requests have no authoritative lane counts. Keep
                // the old fallback: a tool-only prefix gets the marker on its
                // final tool, while a system block carries it otherwise.
                if marks && system_parts.is_empty() {
                    if let Some(tool) = tools.last_mut() {
                        tool["cache_control"] = breakpoint.clone();
                    }
                }
            }
            if !system_parts.is_empty() {
                if marks {
                    let blocks: Vec<Value> = if request.cache_identity.is_some() {
                        system_parts
                            .into_iter()
                            .enumerate()
                            .map(|(index, text)| {
                                let mut block = json!({"type": "text", "text": text});
                                if index == 0 {
                                    block["cache_control"] = breakpoint.clone();
                                }
                                block
                            })
                            .collect()
                    } else {
                        let mut block = json!({
                            "type": "text",
                            "text": system_parts.join("\n\n"),
                        });
                        block["cache_control"] = breakpoint;
                        vec![block]
                    };
                    obj.insert("system".into(), Value::Array(blocks));
                } else {
                    obj.insert("system".into(), json!(system_parts.join("\n\n")));
                }
            }
        }
        // The closing run goes on after every marker is placed, so no marker
        // lands on it and every marked block precedes it.
        if !tail_parts.is_empty() {
            place_system_run(
                &mut messages,
                tail_parts,
                None,
                accepts_system,
                &mut Vec::new(),
            );
        }
        // The initial payload is assembled before marker placement so the
        // lane logic can work on neutral `Value`s. Replace its message array
        // with the marked representation before returning the wire body.
        obj.insert("messages".into(), Value::Array(messages));
        if !tools.is_empty() {
            obj.insert("tools".into(), Value::Array(tools));
        }
        if !request.tools.is_empty() || request.tool_choice != ToolChoice::Auto {
            let choice = match &request.tool_choice {
                ToolChoice::Auto => json!({"type": "auto"}),
                ToolChoice::None => json!({"type": "none"}),
                ToolChoice::Required => json!({"type": "any"}),
                ToolChoice::Named(name) => json!({"type": "tool", "name": name}),
            };
            obj.insert("tool_choice".into(), choice);
        }
        if let Some(temp) = request.sampling.temperature {
            obj.insert("temperature".into(), json!(temp));
        }
        if let Some(top_p) = request.sampling.top_p {
            obj.insert("top_p".into(), json!(top_p));
        }
        if !request.stop.is_empty() {
            obj.insert("stop_sequences".into(), json!(request.stop));
        }

        let mut output_config = Map::new();
        if let Some(reasoning) = &request.reasoning {
            if let Some(mut thinking) = thinking_config(reasoning, &mut output_config) {
                if let Some(behavior) = self.config.thinking_block_binding {
                    thinking["block_binding"] = json!({"prefix_mismatch_behavior": behavior});
                }
                obj.insert("thinking".into(), thinking);
            }
        }
        if !obj.contains_key("thinking") && self.config.binds_default_thinking(request) {
            // The model thinks anyway; declaring the default lets the binding
            // control ride along, so a changed prefix drops a block instead of
            // failing an enforced request.
            obj.insert(
                "thinking".into(),
                json!({
                    "type": "adaptive",
                    "block_binding": {
                        "prefix_mismatch_behavior": self.config.thinking_block_binding,
                    },
                }),
            );
        }
        if let Some(structured) = &request.structured_output {
            output_config.insert(
                "format".into(),
                json!({
                    "type": "json_schema",
                    "schema": structured.schema,
                }),
            );
        }
        if !output_config.is_empty() {
            obj.insert("output_config".into(), Value::Object(output_config));
        }

        if let Value::Object(extensions) = &request.vendor_extensions {
            for (key, value) in extensions {
                // Normalized fields own their wire semantics. Extensions add
                // endpoint-specific options but cannot replace those fields.
                obj.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        Ok(payload)
    }
}

/// Maps the neutral reasoning config to Messages API thinking controls.
///
/// A named effort selects adaptive thinking plus `output_config.effort`
/// (current models); a bare token budget selects the legacy
/// `{"type": "enabled", "budget_tokens": N}` form (pre-4.7 models). Which
/// form a given model accepts is the caller's policy, exactly as with
/// sampling parameters.
fn thinking_config(cfg: &ReasoningConfig, output_config: &mut Map<String, Value>) -> Option<Value> {
    if let Some(effort) = &cfg.effort {
        output_config.insert("effort".into(), json!(effort));
        return Some(json!({"type": "adaptive"}));
    }
    let budget = cfg.max_tokens?;
    Some(json!({"type": "enabled", "budget_tokens": budget}))
}

/// Adds an Anthropic cache marker to the final cacheable content block of one
/// wire message. Text-only messages are expanded to the block form because the
/// marker belongs to a content block, not the message envelope. Thinking and
/// redacted-thinking blocks are skipped because Anthropic rejects
/// `cache_control` on thinking blocks.
fn mark_message(message: &mut Value) -> bool {
    if let Some(text) = message
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        message["content"] = json!([{
            "type": "text",
            "text": text,
            "cache_control": {"type": "ephemeral"},
        }]);
        return true;
    }
    if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(block) = blocks.iter_mut().rev().find(|block| {
            block.is_object()
                && !matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("thinking" | "redacted_thinking")
                )
        }) {
            block["cache_control"] = json!({"type": "ephemeral"});
            return true;
        }
    }
    false
}

/// Renders one canonical non-system message into an Anthropic wire message.
///
/// Returns `None` when nothing representable survives (e.g. an assistant
/// message that held only unsigned reasoning).
fn to_anthropic_message(msg: &Message) -> Option<Value> {
    match msg.role {
        Role::System => None,
        Role::User => {
            let blocks = user_blocks(&msg.content);
            (!blocks.is_empty()).then(|| wire_message("user", blocks, &msg.content))
        }
        Role::Assistant => {
            let mut blocks = Vec::new();
            for part in &msg.content {
                match part {
                    ContentPart::Text { text } => {
                        if !text.is_empty() {
                            blocks.push(json!({"type": "text", "text": text}));
                        }
                    }
                    ContentPart::Reasoning {
                        text,
                        redacted: true,
                        ..
                    } => {
                        blocks.push(json!({"type": "redacted_thinking", "data": text}));
                    }
                    ContentPart::Reasoning {
                        text,
                        redacted: false,
                        signature: Some(signature),
                        ..
                    } => {
                        blocks.push(json!({
                            "type": "thinking",
                            "thinking": text,
                            "signature": signature,
                        }));
                    }
                    // Unsigned thinking cannot be replayed — the API rejects
                    // thinking blocks without their integrity signature.
                    ContentPart::Reasoning { .. } => {}
                    ContentPart::ToolCall(call) => {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id.as_str(),
                            "name": call.name,
                            "input": call.arguments,
                        }));
                    }
                    ContentPart::Image { .. }
                    | ContentPart::Audio { .. }
                    | ContentPart::ToolResult(_) => {}
                }
            }
            (!blocks.is_empty()).then(|| json!({"role": "assistant", "content": blocks}))
        }
        // Tool results are user-role content blocks on the Anthropic wire.
        Role::Tool => {
            let mut blocks = Vec::new();
            for part in &msg.content {
                if let ContentPart::ToolResult(result) = part {
                    let content = user_blocks(&result.content);
                    let mut block = json!({
                        "type": "tool_result",
                        "tool_use_id": result.call_id.as_str(),
                        "content": content,
                    });
                    if result.is_error {
                        block
                            .as_object_mut()
                            .expect("tool_result is an object")
                            .insert("is_error".into(), json!(true));
                    }
                    blocks.push(block);
                }
            }
            (!blocks.is_empty()).then(|| json!({"role": "user", "content": blocks}))
        }
    }
}

/// A user-side message keeps the plain-string shape when it is text-only;
/// anything multimodal switches to the content-array form.
fn wire_message(role: &str, blocks: Vec<Value>, parts: &[ContentPart]) -> Value {
    let text_only = parts
        .iter()
        .all(|part| matches!(part, ContentPart::Text { .. }));
    if text_only {
        let text: Vec<&str> = parts.iter().filter_map(ContentPart::as_text).collect();
        return json!({"role": role, "content": text.join("\n")});
    }
    json!({"role": role, "content": blocks})
}

/// Renders text and image parts as Anthropic content blocks, in order.
fn user_blocks(parts: &[ContentPart]) -> Vec<Value> {
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            ContentPart::Text { text } => {
                if !text.is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
            }
            ContentPart::Image { url, .. } => {
                blocks.push(json!({"type": "image", "source": image_source(url)}));
            }
            _ => {}
        }
    }
    blocks
}

/// Splits a `data:` URI into the base64 source form the Messages API
/// requires; anything else is forwarded as a URL source.
fn image_source(url: &str) -> Value {
    if let Some((media_type, data)) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .and_then(|(header, data)| {
            header
                .strip_suffix(";base64")
                .map(|media_type| (media_type, data))
        })
    {
        return json!({
            "type": "base64",
            "media_type": media_type,
            "data": data,
        });
    }
    json!({"type": "url", "url": url})
}

// Validate images before serialization and transport, including nested tool results.
fn validate_images(messages: &[Message]) -> Result<(), ProviderError> {
    fn validate_parts(parts: &[ContentPart]) -> Result<(), ProviderError> {
        for part in parts {
            match part {
                ContentPart::Image { url, .. } => {
                    if let Some((header, payload)) = url
                        .strip_prefix("data:")
                        .and_then(|rest| rest.split_once(','))
                    {
                        let media_type = header.split(';').next().unwrap_or_default();
                        if media_type.trim().is_empty() || payload.trim().is_empty() {
                            return Err(ProviderError::new(
                                ProviderErrorKind::BadRequest,
                                "Anthropic image data URI requires a media type and payload",
                            ));
                        }
                    }
                }
                ContentPart::ToolResult(result) => validate_parts(&result.content)?,
                _ => {}
            }
        }
        Ok(())
    }
    for message in messages {
        validate_parts(&message.content)?;
    }
    Ok(())
}

async fn wait_for_deadline(deadline: Deadline) {
    match deadline.remaining_millis(&SystemClock) {
        Some(0) => {}
        Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        None => pending::<()>().await,
    }
}

// Mirrors `openai::push_utf8`: buffers split multi-byte sequences across HTTP
// chunk boundaries so the SSE parser only ever sees complete UTF-8.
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
            "Anthropic stream contained invalid UTF-8",
        )),
    }
}

// ---- Anthropic streaming wire types (all fields tolerant of omissions) ----

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireEvent {
    MessageStart {
        message: WireMessageStart,
    },
    ContentBlockStart {
        index: u32,
        content_block: WireContentBlock,
    },
    ContentBlockDelta {
        index: u32,
        delta: WireBlockDelta,
    },
    ContentBlockStop {
        #[allow(dead_code)]
        index: u32,
    },
    MessageDelta {
        delta: WireMessageDelta,
        #[serde(default)]
        usage: Option<WireUsage>,
    },
    MessageStop,
    Ping,
    Error {
        error: WireError,
    },
    /// Unknown event types are forward-compatibility, not failures.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct WireMessageStart {
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireContentBlock {
    Text {
        #[serde(default)]
        text: String,
        #[serde(default)]
        citations: Vec<Value>,
    },
    ServerToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    WebSearchToolResult {
        tool_use_id: String,
        content: Value,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
    },
    RedactedThinking {
        #[serde(default)]
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireBlockDelta {
    TextDelta {
        #[serde(default)]
        text: String,
    },
    CitationsDelta {
        citation: Value,
    },
    ThinkingDelta {
        #[serde(default)]
        thinking: String,
    },
    SignatureDelta {
        #[serde(default)]
        signature: String,
    },
    InputJsonDelta {
        #[serde(default)]
        partial_json: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct WireMessageDelta {
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    server_tool_use: Option<WireServerToolUsage>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct WireServerToolUsage {
    #[serde(default)]
    web_search_requests: Option<u64>,
}

fn search_disabled(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    (message.contains("web_search") || message.contains("web search"))
        && [
            "not enabled",
            "disabled",
            "unavailable",
            "not available",
            "not allowed",
            "not supported",
            "permission",
            "not permitted",
            "not authorized",
        ]
        .iter()
        .any(|phrase| message.contains(phrase))
}

fn search_disabled_error() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Unsupported,
        "hosted web search is not enabled for this account",
    )
}

#[derive(Debug, Deserialize)]
struct WireError {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    /// Provider reason, checked against the request before it is exposed.
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    retry_after_ms: Option<u64>,
}

fn map_stop_reason(raw: &str) -> FinishReason {
    match raw {
        "tool_use" => FinishReason::ToolCalls,
        "max_tokens" => FinishReason::Length,
        "refusal" => FinishReason::ContentFilter,
        // `end_turn`, `stop_sequence`, `pause_turn`, and anything newer all
        // read as a natural stop to the neutral vocabulary.
        _ => FinishReason::Stop,
    }
}

fn map_error(error: WireError, credentials: &RequestCredentials) -> ProviderError {
    if error.message.as_deref().is_some_and(search_disabled) {
        return search_disabled_error();
    }
    let (kind, message, safe_type) = match error.kind.as_deref() {
        Some("overloaded_error") => (
            ProviderErrorKind::Server,
            "Anthropic provider is overloaded",
            "overloaded_error",
        ),
        Some("rate_limit_error") => (
            ProviderErrorKind::RateLimited,
            "Anthropic provider rate limit exceeded",
            "rate_limit_error",
        ),
        Some("authentication_error") => (
            ProviderErrorKind::Auth,
            "Anthropic provider authentication rejected",
            "authentication_error",
        ),
        Some("permission_error") => (
            ProviderErrorKind::Auth,
            "Anthropic provider permission denied",
            "permission_error",
        ),
        Some("invalid_request_error") => (
            ProviderErrorKind::BadRequest,
            "Anthropic provider rejected the request",
            "invalid_request_error",
        ),
        Some("not_found_error") => (
            ProviderErrorKind::BadRequest,
            "Anthropic provider resource not found",
            "not_found_error",
        ),
        Some("api_error") => (
            ProviderErrorKind::Server,
            "Anthropic provider service failure",
            "api_error",
        ),
        _ => (
            ProviderErrorKind::Server,
            "Anthropic provider reported a stream error",
            "unknown",
        ),
    };
    let mut mapped = ProviderError::new(kind, message);
    mapped.metadata.insert("provider.error_type", safe_type);
    if matches!(
        kind,
        ProviderErrorKind::Server | ProviderErrorKind::RateLimited
    ) {
        mapped.retryable = true;
        mapped.retry_after_ms = error.retry_after_ms;
    }
    error_redaction::with_reason(mapped, error.message.as_deref(), credentials)
}

fn decode_event(data: &str) -> Result<WireEvent, ProviderError> {
    if data == "[DONE]" {
        return Ok(WireEvent::MessageStop);
    }
    serde_json::from_str::<WireEvent>(data).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::MalformedStream,
            "invalid Anthropic stream event",
        )
    })
}

#[derive(Debug, Default)]
struct SearchTextBlock {
    text: String,
    citations: Vec<(usize, agent_runtime_core::provider::HostedSource)>,
}

fn text_citation(
    text: &str,
    citation: &Value,
) -> Option<(usize, agent_runtime_core::provider::HostedSource)> {
    if citation.get("type").and_then(Value::as_str) != Some("web_search_result_location") {
        return None;
    }
    let source = super::hosted::source(citation, "url")?;
    // cited_text may quote the retrieved document rather than the generated
    // answer. In that case the citation delta closes the current text span.
    let end = citation
        .get("cited_text")
        .and_then(Value::as_str)
        .and_then(|cited| {
            text.rfind(cited)
                .map(|start| start.saturating_add(cited.len()))
        })
        .unwrap_or(text.len());
    Some((end, source))
}

/// Per-stream state for mapping block-indexed events onto neutral events.
#[derive(Default)]
struct StreamState {
    credentials: RequestCredentials,
    buffer_text: bool,
    text: BTreeMap<u32, SearchTextBlock>,
    search_inputs: BTreeMap<u32, (String, String)>,
    searches: BTreeMap<String, Option<String>>,
    search_count: u64,
    reported_searches: Option<u64>,
    /// Cumulative output tokens already reported as usage.
    reported_output: u64,
    /// The Messages stream has one input-usage boundary. A repeated boundary
    /// is malformed rather than duplicate cache evidence.
    usage_reported: bool,
    /// The finish reason reported by `message_delta`, held until the stream
    /// terminates.
    pending_finish: Option<FinishReason>,
    /// Initial tool input waits until block stop; any JSON delta supersedes it.
    initial_inputs: BTreeMap<u32, Value>,
    /// Hosted-search sources an earlier text block of this message linked.
    linked_sources: std::collections::BTreeSet<String>,
}

fn emit_initial_input(index: u32, input: Value, out: &mut Vec<ProviderStreamEvent>) {
    out.push(ProviderStreamEvent::ToolCallDelta {
        index,
        id: None,
        name: None,
        arguments_fragment: input.to_string(),
    });
}

fn flush_initial_inputs(state: &mut StreamState, out: &mut Vec<ProviderStreamEvent>) {
    for (index, input) in std::mem::take(&mut state.initial_inputs) {
        emit_initial_input(index, input, out);
    }
}

fn finish_text(state: &mut StreamState, index: u32, out: &mut Vec<ProviderStreamEvent>) {
    if let Some(SearchTextBlock { text, citations }) = state.text.remove(&index) {
        if !text.is_empty() {
            out.push(ProviderStreamEvent::TextDelta {
                text: super::hosted::render(&text, citations, &mut state.linked_sources),
            });
        }
    }
}

fn observe_search_usage(state: &mut StreamState, usage: &WireUsage) {
    if let Some(count) = usage
        .server_tool_use
        .as_ref()
        .and_then(|usage| usage.web_search_requests)
    {
        state.reported_searches = Some(state.reported_searches.unwrap_or(0).max(count));
    }
}

/// Maps one decoded event to zero or more neutral events.
///
/// Returns `true` when the stream reached its `message_stop` terminal.
fn event_to_events(
    event: WireEvent,
    state: &mut StreamState,
    out: &mut Vec<ProviderStreamEvent>,
) -> Result<bool, ProviderError> {
    match event {
        WireEvent::MessageStart { message } => {
            if let Some(usage) = message.usage {
                observe_search_usage(state, &usage);
                if state.usage_reported {
                    return Err(ProviderError::new(
                        ProviderErrorKind::MalformedStream,
                        "Anthropic stream reported input usage more than once",
                    ));
                }
                state.usage_reported = true;
                let uncached = usage.input_tokens.unwrap_or(0);
                let cached = usage.cache_read_input_tokens;
                let written = usage.cache_creation_input_tokens;
                let mut delta = UsageDelta::new();
                if uncached > 0 {
                    delta.add(CounterKind::InputUncached, uncached);
                }
                if cached.unwrap_or(0) > 0 {
                    delta.add(CounterKind::InputCached, cached.unwrap_or(0));
                }
                if written.unwrap_or(0) > 0 {
                    delta.add(CounterKind::CacheWrite, written.unwrap_or(0));
                }
                if cached.is_some() || written.is_some() {
                    out.push(ProviderStreamEvent::CacheObservation {
                        read_tokens: cached,
                        write_tokens: written,
                    });
                }
                if !delta.is_empty() {
                    out.push(ProviderStreamEvent::Usage { delta });
                }
            }
        }
        WireEvent::ContentBlockStart {
            index,
            content_block,
        } => match content_block {
            WireContentBlock::Text { text, citations } => {
                if state.buffer_text || !citations.is_empty() {
                    let citations = citations
                        .iter()
                        .filter_map(|citation| text_citation(&text, citation))
                        .collect();
                    state
                        .text
                        .insert(index, SearchTextBlock { text, citations });
                } else if !text.is_empty() {
                    out.push(ProviderStreamEvent::TextDelta { text });
                }
            }
            WireContentBlock::ServerToolUse { id, name, input } => {
                state.buffer_text = true;
                if name != "web_search" {
                    return Err(ProviderError::new(
                        ProviderErrorKind::Unsupported,
                        "unsupported Anthropic server tool",
                    ));
                }
                let query = input
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                state.search_count = state.search_count.saturating_add(1);
                state.searches.insert(id.clone(), query);
                state.search_inputs.insert(index, (id, String::new()));
            }
            WireContentBlock::WebSearchToolResult {
                tool_use_id,
                content,
            } => {
                let query = state.searches.remove(&tool_use_id).ok_or_else(|| {
                    ProviderError::new(
                        ProviderErrorKind::MalformedStream,
                        "Anthropic search result has no server tool use",
                    )
                })?;
                if content
                    .get("error_code")
                    .and_then(Value::as_str)
                    .is_some_and(|code| {
                        [
                            "unavailable",
                            "not_enabled",
                            "web_search_not_enabled",
                            "tool_not_enabled",
                            "permission_denied",
                        ]
                        .contains(&code)
                    })
                {
                    out.push(ProviderStreamEvent::HostedSearch {
                        action: None,
                        query,
                        sources: Vec::new(),
                    });
                    return Err(search_disabled_error());
                }
                let sources = content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|result| {
                        result.get("type").and_then(Value::as_str) == Some("web_search_result")
                    })
                    .filter_map(|result| super::hosted::source(result, "url"))
                    .collect();
                out.push(ProviderStreamEvent::HostedSearch {
                    action: None,
                    query,
                    sources,
                });
            }
            WireContentBlock::Thinking { thinking } => {
                if !thinking.is_empty() {
                    out.push(ProviderStreamEvent::ReasoningDelta {
                        text: thinking,
                        redacted: false,
                        signature: None,
                    });
                }
            }
            WireContentBlock::RedactedThinking { data } => {
                // The encrypted payload rides as redacted reasoning so a
                // faithful replay can reconstruct the block verbatim.
                out.push(ProviderStreamEvent::ReasoningDelta {
                    text: data,
                    redacted: true,
                    signature: None,
                });
            }
            WireContentBlock::ToolUse { id, name, input } => {
                if input.as_object().is_some_and(|object| !object.is_empty()) {
                    state.initial_inputs.insert(index, input);
                }
                out.push(ProviderStreamEvent::ToolCallDelta {
                    index,
                    id: Some(id),
                    name: Some(name),
                    arguments_fragment: String::new(),
                });
            }
            WireContentBlock::Unknown => {}
        },
        WireEvent::ContentBlockDelta { index, delta } => match delta {
            WireBlockDelta::TextDelta { text } => {
                if state.buffer_text || state.text.contains_key(&index) {
                    state.text.entry(index).or_default().text.push_str(&text);
                } else if !text.is_empty() {
                    out.push(ProviderStreamEvent::TextDelta { text });
                }
            }
            WireBlockDelta::CitationsDelta { citation } => {
                let block = state.text.entry(index).or_default();
                if let Some(citation) = text_citation(&block.text, &citation) {
                    block.citations.push(citation);
                }
            }
            WireBlockDelta::ThinkingDelta { thinking } => {
                if !thinking.is_empty() {
                    out.push(ProviderStreamEvent::ReasoningDelta {
                        text: thinking,
                        redacted: false,
                        signature: None,
                    });
                }
            }
            WireBlockDelta::SignatureDelta { signature } => {
                // The signature closes the thinking block it trails; it rides
                // a text-less delta so the runtime can seal the assembled
                // reasoning part for verbatim replay.
                if !signature.is_empty() {
                    out.push(ProviderStreamEvent::ReasoningDelta {
                        text: String::new(),
                        redacted: false,
                        signature: Some(signature),
                    });
                }
            }
            WireBlockDelta::InputJsonDelta { partial_json } => {
                state.initial_inputs.remove(&index);
                if let Some((_, input)) = state.search_inputs.get_mut(&index) {
                    input.push_str(&partial_json);
                } else if !partial_json.is_empty() {
                    out.push(ProviderStreamEvent::ToolCallDelta {
                        index,
                        id: None,
                        name: None,
                        arguments_fragment: partial_json,
                    });
                }
            }
            WireBlockDelta::Unknown => {}
        },
        WireEvent::MessageDelta { delta, usage } => {
            if let Some(usage) = &usage {
                observe_search_usage(state, usage);
            }
            if let Some(total) = usage.and_then(|usage| usage.output_tokens) {
                // `output_tokens` is cumulative; report only the growth.
                let grown = total.saturating_sub(state.reported_output);
                if grown > 0 {
                    state.reported_output = total;
                    out.push(ProviderStreamEvent::Usage {
                        delta: UsageDelta::new().with(CounterKind::Output, grown),
                    });
                }
            }
            if let Some(reason) = delta.stop_reason.as_deref() {
                state.pending_finish = Some(map_stop_reason(reason));
            }
        }
        WireEvent::ContentBlockStop { index } => {
            finish_text(state, index, out);
            if let Some(input) = state.initial_inputs.remove(&index) {
                emit_initial_input(index, input, out);
            }
            if let Some((id, input)) = state
                .search_inputs
                .remove(&index)
                .filter(|(_, input)| !input.is_empty())
            {
                let input: Value = serde_json::from_str(&input).map_err(|_| {
                    ProviderError::new(
                        ProviderErrorKind::MalformedStream,
                        "invalid Anthropic hosted search input",
                    )
                })?;
                state.searches.insert(
                    id,
                    input
                        .get("query")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                );
            }
        }
        WireEvent::MessageStop => {
            for index in state.text.keys().copied().collect::<Vec<_>>() {
                finish_text(state, index, out);
            }
            flush_initial_inputs(state, out);
            for (_, query) in std::mem::take(&mut state.searches) {
                out.push(ProviderStreamEvent::HostedSearch {
                    action: None,
                    query,
                    sources: Vec::new(),
                });
            }
            if let Some(count) = state
                .reported_searches
                .or((state.search_count > 0).then_some(state.search_count))
            {
                out.push(ProviderStreamEvent::Usage {
                    delta: UsageDelta::new().with(CounterKind::WebSearchRequests, count),
                });
            }
            return Ok(true);
        }
        WireEvent::Error { error } => return Err(map_error(error, &state.credentials)),
        WireEvent::Ping | WireEvent::Unknown => {}
    }
    Ok(false)
}

#[async_trait]
impl<T: HttpTransport> Provider for AnthropicProvider<T> {
    fn credential_binding(
        &self,
    ) -> Option<agent_runtime_core::provider_credential::CredentialBinding<'_>> {
        self.config
            .api_key
            .as_ref()
            .map(agent_runtime_core::provider_credential::CredentialBinding::static_key)
    }

    fn pre_output_replay_safe(&self, request: &ProviderRequest) -> bool {
        request.hosted_tools.iter().all(|tool| {
            matches!(
                tool,
                agent_runtime_core::provider::HostedTool::WebSearch { .. }
            )
        })
    }

    fn requires_nonempty_assistant_content(&self) -> bool {
        true
    }

    fn describe(&self) -> Vec<ModelDescriptor> {
        vec![ModelDescriptor {
            id: self.config.model.clone(),
            display_name: self.config.model.to_string(),
            vendor: "anthropic".into(),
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
        super::tool_names::validate(&request)?;
        let tool_names = super::tool_names::ToolNames::new(&request);
        let payload = self.build_payload(&request)?;
        let body = serde_json::to_vec(&payload).map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::BadRequest,
                "Anthropic request could not be encoded",
            )
        })?;
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            (
                "anthropic-version".to_string(),
                ANTHROPIC_VERSION.to_string(),
            ),
        ];
        if let Some(key) = &self.config.api_key {
            headers.push(("x-api-key".into(), key.expose().to_owned()));
        }
        let mut beta_header_index = None;
        let mut betas = Vec::new();
        for (name, value) in &self.config.extra_headers {
            if name.eq_ignore_ascii_case("anthropic-beta") {
                if beta_header_index.is_none() {
                    beta_header_index = Some(headers.len());
                    headers.push((name.clone(), String::new()));
                }
                for beta in value
                    .split(',')
                    .map(str::trim)
                    .filter(|beta| !beta.is_empty())
                {
                    if !betas.contains(&beta) {
                        betas.push(beta);
                    }
                }
            } else {
                headers.push((name.clone(), value.clone()));
            }
        }
        let binding_attached = self.config.binds_thinking_blocks(&request);
        if binding_attached && !betas.contains(&THINKING_BLOCK_BINDING_BETA) {
            betas.push(THINKING_BLOCK_BINDING_BETA);
        }
        if let Some(index) = beta_header_index {
            headers[index].1 = betas.join(",");
        } else if !betas.is_empty() {
            headers.push(("anthropic-beta".into(), betas.join(",")));
        }

        let http = HttpRequest {
            url: format!("{}/messages", self.config.base_url.trim_end_matches('/')),
            headers,
            body,
        };
        let credentials = RequestCredentials::from_request(&http);
        let post = self.transport.post_response(http);
        tokio::pin!(post);
        let response = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return Err(ProviderError::new(ProviderErrorKind::Cancelled, "cancelled"));
            }
            _ = wait_for_deadline(ctx.deadline) => {
                return Err(ProviderError::new(
                    ProviderErrorKind::Timeout,
                    "provider deadline elapsed",
                ));
            }
            result = &mut post => result.map_err(|error| {
                if search_disabled(&error.message) {
                    search_disabled_error()
                } else {
                    error_redaction::sanitize(error, &credentials)
                }
            })?,
        };
        if !(200..300).contains(&response.status) {
            let status = response.status;
            let mut body = response.body;
            let mut bytes = Vec::new();
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = ctx.cancel.cancelled() => return Err(ProviderError::new(ProviderErrorKind::Cancelled, "cancelled")),
                    _ = wait_for_deadline(ctx.deadline) => return Err(ProviderError::new(ProviderErrorKind::Timeout, "provider deadline elapsed")),
                    chunk = body.next() => chunk,
                };
                let Some(chunk) = chunk else {
                    break;
                };
                let chunk =
                    chunk.map_err(|error| error_redaction::sanitize(error, &credentials))?;
                if bytes.len().saturating_add(chunk.len()) > 1_048_576 {
                    return Err(ProviderError::new(
                        ProviderErrorKind::BadRequest,
                        "Anthropic error response exceeded its bound",
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            if let Some(error) = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| value.get("error").cloned())
                .and_then(|error| serde_json::from_value::<WireError>(error).ok())
            {
                return Err(map_error(error, &credentials));
            }
            return Err(ProviderError::new(
                if status >= 500 {
                    ProviderErrorKind::Server
                } else {
                    ProviderErrorKind::BadRequest
                },
                "Anthropic request was rejected",
            ));
        }
        // Read before the body moves: these headers describe the credential
        // that served this attempt, and nothing downstream can recover them
        // once the stream is running.
        let rate_limits = ratelimit::snapshot_from_headers(&response.headers);
        let mut bytes = response.body;
        let cancel = ctx.cancel.clone();
        let deadline = ctx.deadline;

        let buffer_text = !request.hosted_tools.is_empty();
        let out = stream! {
            // Emitted first so a consumer sees the limit state that governed
            // this attempt before any of its output.
            if !rate_limits.is_empty() {
                yield ProviderStreamEvent::RateLimit { snapshot: rate_limits };
            }
            let mut parser = super::sse::SseFrameParser::new();
            let mut pending_bytes = Vec::new();
            let mut state = StreamState { credentials, buffer_text, ..StreamState::default() };
            let mut saw_event = false;
            let mut emitted_finish = false;

            'outer: loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        yield ProviderStreamEvent::Error {
                            error: ProviderError::new(ProviderErrorKind::Cancelled, "cancelled"),
                        };
                        return;
                    }
                    _ = wait_for_deadline(deadline) => {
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
                    Err(e) => {
                        yield ProviderStreamEvent::Error { error: error_redaction::sanitize(e, &state.credentials) };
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
                for frame in parser.drain_frames() {
                    let data = frame.data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    match decode_event(data) {
                        Ok(event) => {
                            saw_event = true;
                            let mut events = Vec::new();
                            match event_to_events(event, &mut state, &mut events) {
                                Ok(stopped) => {
                                    for ev in events {
                                        yield ev;
                                    }
                                    if stopped {
                                        yield ProviderStreamEvent::Finish {
                                            reason: state
                                                .pending_finish
                                                .unwrap_or(FinishReason::Stop),
                                        };
                                        emitted_finish = true;
                                        break 'outer;
                                    }
                                }
                                Err(error) => {
                                    for ev in events {
                                        yield ev;
                                    }
                                    yield ProviderStreamEvent::Error { error };
                                    return;
                                }
                            }
                        }
                        Err(error) => {
                            yield ProviderStreamEvent::Error { error };
                            return;
                        }
                    }
                }
            }

            if !pending_bytes.is_empty() {
                yield ProviderStreamEvent::Error {
                    error: ProviderError::new(
                        ProviderErrorKind::MalformedStream,
                        "Anthropic stream ended with incomplete UTF-8",
                    ),
                };
                return;
            }

            // Flush any trailing partial frame.
            if !emitted_finish {
                if let Some(frame) = parser.finish() {
                    let data = frame.data.trim();
                    if !data.is_empty() {
                        match decode_event(data) {
                            Ok(event) => {
                                saw_event = true;
                                let mut events = Vec::new();
                                match event_to_events(event, &mut state, &mut events) {
                                    Ok(stopped) => {
                                        for ev in events {
                                            yield ev;
                                        }
                                        if stopped {
                                            yield ProviderStreamEvent::Finish {
                                                reason: state
                                                    .pending_finish
                                                    .unwrap_or(FinishReason::Stop),
                                            };
                                            emitted_finish = true;
                                        }
                                    }
                                    Err(error) => {
                                        for ev in events {
                                            yield ev;
                                        }
                                        yield ProviderStreamEvent::Error { error };
                                        return;
                                    }
                                }
                            }
                            Err(error) => {
                                yield ProviderStreamEvent::Error { error };
                                return;
                            }
                        }
                    }
                }
            }

            // A stream that ended without `message_stop` but did carry events
            // still terminates with an honest Finish.
            if !emitted_finish && (saw_event || state.pending_finish.is_some()) {
                let mut events = Vec::new();
                flush_initial_inputs(&mut state, &mut events);
                for event in events { yield event; }
                yield ProviderStreamEvent::Finish {
                    reason: state.pending_finish.unwrap_or(FinishReason::Stop),
                };
            }
        };
        Ok(tool_names.restore_stream(Box::pin(out), false))
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn a_stream_rejection_carries_only_a_checked_provider_reason() {
        for (message, expected) in [
            ("Invalid\nargument", Some("Invalid argument")),
            ("Echoed anthropic-test-key", None),
        ] {
            let frame = format!(
                "data: {}\n\n",
                json!({"type":"error","error":{"type":"invalid_request_error","message":message}})
            );
            let provider = AnthropicProvider::new(
                ReplayTransport::new(vec![&frame]),
                AnthropicConfig::new("http://x/v1", "claude-test")
                    .with_api_key(Secret::new("anthropic-test-key")),
            );
            let events = collect(
                provider
                    .stream(
                        ProviderRequest::new(ModelId::new("claude-test"), vec![]),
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
                    .map(|reason| format!("Anthropic provider rejected the request: {reason}"))
                    .unwrap_or_else(|| "Anthropic provider rejected the request".into())
            );
            assert!(!format!("{events:?}").contains("anthropic-test-key"));
        }
    }
    use super::*;
    use agent_runtime_core::cancel::Cancellation;
    use agent_runtime_core::content::{ToolCall, ToolResultBlock};
    use agent_runtime_core::ids::{AttemptId, RequestId, SessionId, ToolCallId};
    use agent_runtime_core::provider::ProviderAttemptPurpose;
    use agent_runtime_core::provider::ToolSchema;
    use agent_runtime_core::provider::{
        CacheIdentity, CacheIdentityFragment, ProviderCacheBehavior, ProviderCacheBoundary,
        ProviderCacheContract, SyntheticConformance,
    };
    use agent_runtime_registry::Fingerprint;
    use std::sync::Mutex;

    #[test]
    fn same_producer_reasoning_keeps_anthropic_request_bytes() {
        use crate::reasoning_history_tests::{history, producer, request};

        let provider = AnthropicProvider::new(
            ReplayTransport::new(vec![]),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let current = producer("anthropic", "claude-test");
        let canonical = history(Some(current.clone()), true);
        let own = request(&canonical, &current, &provider);
        assert_eq!(own.messages, canonical);
        let legacy = request(&history(None, true), &current, &provider);
        assert_eq!(
            serde_json::to_vec(&provider.build_payload(&own).unwrap()).unwrap(),
            serde_json::to_vec(&provider.build_payload(&legacy).unwrap()).unwrap()
        );
    }

    #[test]
    fn foreign_reasoning_is_omitted_before_anthropic_validation() {
        use crate::reasoning_history_tests::{
            assert_no_foreign_reasoning, history, producer, request,
        };

        let provider = AnthropicProvider::new(
            ReplayTransport::new(vec![]),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let current = producer("anthropic", "claude-test");
        let canonical = history(Some(producer("foreign-provider", "foreign-model")), true);
        let projected = request(&canonical, &current, &provider);
        assert_eq!(projected.messages.len(), canonical.len() - 1);
        let body = provider.build_payload(&projected).unwrap();
        assert_no_foreign_reasoning(&body);
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(
            body["messages"][1]["content"],
            json!([{"type": "text", "text": "visible answer", "cache_control": {"type": "ephemeral"}}])
        );
    }

    /// A transport that replays fixed SSE byte chunks and records the request.
    #[derive(Debug)]
    struct ReplayTransport {
        chunks: Mutex<Option<Vec<Vec<u8>>>>,
        recorded: Mutex<Option<HttpRequest>>,
    }
    impl ReplayTransport {
        fn new(chunks: Vec<&str>) -> Self {
            Self {
                chunks: Mutex::new(Some(
                    chunks.into_iter().map(|c| c.as_bytes().to_vec()).collect(),
                )),
                recorded: Mutex::new(None),
            }
        }

        fn recorded(&self) -> HttpRequest {
            self.recorded
                .lock()
                .unwrap()
                .clone()
                .expect("a request was sent")
        }

        fn was_called(&self) -> bool {
            self.recorded.lock().unwrap().is_some()
        }
    }
    #[async_trait]
    impl HttpTransport for ReplayTransport {
        async fn post_stream(
            &self,
            request: HttpRequest,
        ) -> Result<super::super::transport::ByteStream, ProviderError> {
            *self.recorded.lock().unwrap() = Some(request);
            let chunks = self.chunks.lock().unwrap().take().unwrap_or_default();
            let out = stream! {
                for c in chunks {
                    yield Ok(c);
                }
            };
            Ok(Box::pin(out))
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

    #[tokio::test]
    async fn echoed_credential_in_stream_error_is_absent_from_display_debug_and_events() {
        for kind in [
            "overloaded_error",
            "rate_limit_error",
            "authentication_error",
            "permission_error",
            "invalid_request_error",
            "not_found_error",
            "api_error",
            "sk-echoed-credential",
        ] {
            let frame = format!(
                "data: {}\n\n",
                json!({"type":"error", "error":{"type":kind,"message":"sk-echoed-credential private prompt", "retry_after_ms":123}})
            );
            let provider = AnthropicProvider::new(
                ReplayTransport::new(vec![&frame]),
                AnthropicConfig::new("http://x/v1", "claude-test")
                    .with_api_key(Secret::new("sk-echoed-credential")),
            );
            let events = collect(
                provider
                    .stream(
                        ProviderRequest::new(ModelId::new("claude-test"), vec![]),
                        ctx(),
                    )
                    .await
                    .unwrap(),
            )
            .await;
            let ProviderStreamEvent::Error { error } = &events[0] else {
                panic!("expected error")
            };
            for rendered in [
                error.to_string(),
                format!("{error:?}"),
                format!("{events:?}"),
                serde_json::to_string(&events).unwrap(),
            ] {
                assert!(!rendered.contains("sk-echoed-credential"));
                assert!(!rendered.contains("private prompt"));
            }
        }
    }

    #[tokio::test]
    async fn initial_input_only_tool_call_preserves_arguments() {
        let frame = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"c1\",\"name\":\"read\",\"input\":{\"path\":\"file\"}}}\n\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n";
        let provider = AnthropicProvider::new(
            ReplayTransport::new(vec![frame, EMPTY_STREAM]),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let events = collect(
            provider
                .stream(
                    ProviderRequest::new(ModelId::new("claude-test"), vec![]),
                    ctx(),
                )
                .await
                .unwrap(),
        )
        .await;
        let arguments: String = events
            .iter()
            .filter_map(|event| match event {
                ProviderStreamEvent::ToolCallDelta {
                    arguments_fragment, ..
                } => Some(arguments_fragment.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            serde_json::from_str::<Value>(&arguments).unwrap(),
            json!({"path":"file"})
        );
    }

    #[tokio::test]
    async fn json_deltas_supersede_initial_input_and_other_blocks_keep_their_input() {
        let frames = [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"read","input":{"old":true}}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"c2","name":"write","input":{"kept":true}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"new\":"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"true}"}}),
            json!({"type":"message_stop"}),
        ];
        let sse: String = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect();
        let provider = AnthropicProvider::new(
            ReplayTransport::new(vec![&sse]),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let events = collect(
            provider
                .stream(
                    ProviderRequest::new(ModelId::new("claude-test"), vec![]),
                    ctx(),
                )
                .await
                .unwrap(),
        )
        .await;
        for (index, expected) in [(0, json!({"new":true})), (1, json!({"kept":true}))] {
            let arguments: String = events
                .iter()
                .filter_map(|event| match event {
                    ProviderStreamEvent::ToolCallDelta {
                        index: i,
                        arguments_fragment,
                        ..
                    } if *i == index => Some(arguments_fragment.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(serde_json::from_str::<Value>(&arguments).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn initial_input_is_flushed_at_done_or_eof_without_block_stop() {
        for terminal in ["data: [DONE]", ""] {
            let start = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"c1\",\"name\":\"read\",\"input\":{\"path\":\"file\"}}}\n\n";
            let provider = AnthropicProvider::new(
                ReplayTransport::new(vec![start, terminal]),
                AnthropicConfig::new("http://x/v1", "claude-test"),
            );
            let events = collect(
                provider
                    .stream(
                        ProviderRequest::new(ModelId::new("claude-test"), vec![]),
                        ctx(),
                    )
                    .await
                    .unwrap(),
            )
            .await;
            assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::ToolCallDelta { arguments_fragment, .. } if arguments_fragment == "{\"path\":\"file\"}")));
            assert!(matches!(
                events.last(),
                Some(ProviderStreamEvent::Finish { .. })
            ));
        }
    }

    #[test]
    fn empty_json_delta_supersedes_initial_input() {
        let mut state = StreamState::default();
        state.initial_inputs.insert(0, json!({"old":true}));
        let mut events = Vec::new();
        event_to_events(
            WireEvent::ContentBlockDelta {
                index: 0,
                delta: WireBlockDelta::InputJsonDelta {
                    partial_json: String::new(),
                },
            },
            &mut state,
            &mut events,
        )
        .unwrap();
        event_to_events(WireEvent::MessageStop, &mut state, &mut events).unwrap();
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn done_sentinel_is_tolerated_in_complete_and_trailing_frames() {
        for frame in ["data: [DONE]\n\n", "data: [DONE]"] {
            let provider = AnthropicProvider::new(
                ReplayTransport::new(vec![frame]),
                AnthropicConfig::new("http://x/v1", "claude-test"),
            );
            let events = collect(
                provider
                    .stream(
                        ProviderRequest::new(ModelId::new("claude-test"), vec![]),
                        ctx(),
                    )
                    .await
                    .unwrap(),
            )
            .await;
            assert!(matches!(
                events.as_slice(),
                [ProviderStreamEvent::Finish {
                    reason: FinishReason::Stop
                }]
            ));
        }
    }

    #[test]
    fn data_uri_parameters_do_not_substitute_for_an_empty_media_type() {
        let message = Message {
            role: Role::User,
            content: vec![ContentPart::Image {
                url: "data:;charset=utf-8;base64,AAAA".into(),
                detail: None,
            }],
        };
        assert_eq!(
            validate_images(&[message]).unwrap_err().kind,
            ProviderErrorKind::BadRequest
        );
    }

    #[tokio::test]
    async fn empty_data_uri_image_is_rejected_before_io() {
        for url in [
            "data:;base64,AAAA",
            "data:image/png;base64,",
            "data:;base64,",
        ] {
            for nested in [false, true] {
                let image = ContentPart::Image {
                    url: url.into(),
                    detail: None,
                };
                let message = if nested {
                    Message::tool_result(ToolResultBlock {
                        call_id: ToolCallId::new("c1"),
                        name: "read".into(),
                        content: vec![image],
                        is_error: false,
                    })
                } else {
                    Message {
                        role: Role::User,
                        content: vec![image],
                    }
                };
                let provider = AnthropicProvider::new(
                    ReplayTransport::new(vec![EMPTY_STREAM]),
                    AnthropicConfig::new("http://x/v1", "claude-test"),
                );
                let error = provider
                    .stream(
                        ProviderRequest::new(ModelId::new("claude-test"), vec![message]),
                        ctx(),
                    )
                    .await
                    .err()
                    .expect("invalid image must fail");
                assert_eq!(error.kind, ProviderErrorKind::BadRequest);
                assert!(!provider.transport().was_called());
            }
        }
    }

    #[tokio::test]
    async fn dotted_and_overlong_names_round_trip_definition_model_and_history() {
        for name in [
            "memory.search".to_owned(),
            format!("mcp__server__{}", "tool".repeat(40)),
        ] {
            let mut request =
                ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
            request.tools.push(ToolSchema {
                name: name.clone(),
                description: "tool".into(),
                input_schema: json!({"type":"object"}),
            });
            request.tool_choice = ToolChoice::Named(name.clone());
            let payload = sent_payload(request.clone()).await;
            let wire = payload["tools"][0]["name"].as_str().unwrap();
            assert!(
                wire.len() <= 64
                    && wire
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            );
            assert_eq!(payload["tool_choice"]["name"], wire);
            let frame = format!(
                "data: {}\n\n",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":wire,"input":{}}})
            );
            let provider = AnthropicProvider::new(
                ReplayTransport::new(vec![&frame, EMPTY_STREAM]),
                AnthropicConfig::new("http://x/v1", "claude-test"),
            );
            let events = collect(provider.stream(request.clone(), ctx()).await.unwrap()).await;
            assert!(events.iter().any(|e| matches!(e, ProviderStreamEvent::ToolCallDelta { name: Some(n), .. } if n == &name)));
            request
                .messages
                .push(Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                    id: ToolCallId::new("c1"),
                    name: name.clone(),
                    arguments: json!({}),
                })]));
            request.messages.push(Message::tool_result(ToolResultBlock {
                call_id: ToolCallId::new("c1"),
                name,
                content: vec![ContentPart::text("ok")],
                is_error: false,
            }));
            let replay = sent_payload(request).await;
            assert_eq!(replay["tools"][0]["name"], wire);
            assert_eq!(replay["messages"][1]["content"][0]["name"], wire);
        }
    }

    const EMPTY_STREAM: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    async fn sent_payload(request: ProviderRequest) -> Value {
        sent_payload_with_config(request, AnthropicConfig::new("http://x/v1", "claude-test"))
            .await
            .expect("Anthropic request is representable")
    }

    async fn sent_payload_with_config(
        request: ProviderRequest,
        config: AnthropicConfig,
    ) -> Result<Value, ProviderError> {
        let recorded = sent_request_with_config(request, config).await?;
        Ok(serde_json::from_slice(&recorded.body).expect("request body is JSON"))
    }

    async fn sent_request_with_config(
        request: ProviderRequest,
        config: AnthropicConfig,
    ) -> Result<HttpRequest, ProviderError> {
        let provider = AnthropicProvider::new(ReplayTransport::new(vec![EMPTY_STREAM]), config);
        let events = collect(provider.stream(request, ctx()).await?).await;
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ProviderStreamEvent::Error { .. }))
        );
        Ok(provider.transport().recorded())
    }

    #[tokio::test]
    async fn user_images_become_anthropic_source_blocks() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![Message {
                role: Role::User,
                content: vec![
                    ContentPart::text("what is in these?"),
                    ContentPart::Image {
                        url: "data:image/png;base64,AAAA".into(),
                        detail: Some("high".into()),
                    },
                    ContentPart::Image {
                        url: "https://example.test/photo.jpg".into(),
                        detail: None,
                    },
                ],
            }],
        );
        let payload = sent_payload(request).await;

        let content = payload["messages"][0]["content"]
            .as_array()
            .expect("content array");
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "AAAA");
        // Anthropic has no `detail` hint; it must not leak onto the wire.
        assert!(content[1].get("detail").is_none());
        assert_eq!(content[2]["source"]["type"], "url");
        assert_eq!(
            content[2]["source"]["url"],
            "https://example.test/photo.jpg"
        );
    }

    #[tokio::test]
    async fn text_only_user_messages_keep_the_plain_string_shape() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![Message::user("no images here")],
        );
        let payload = sent_payload(request).await;
        assert_eq!(payload["messages"][0]["content"], "no images here");
    }

    #[tokio::test]
    async fn request_model_mismatch_is_rejected_before_anthropic_transport() {
        let transport = ReplayTransport::new(vec![EMPTY_STREAM]);
        let provider = AnthropicProvider::new(
            transport,
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let request = ProviderRequest::new(ModelId::new("claude-other"), vec![Message::user("hi")]);
        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("adapter must reject a request for another model");
        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert!(!provider.transport().was_called());
    }

    #[tokio::test]
    async fn normalized_contract_controls_anthropic_marker_over_legacy_field() {
        let mut config = AnthropicConfig::new("http://x/v1", "claude-test");
        config.capabilities.prompt_cache =
            agent_runtime_core::provider::PromptCacheControl::Implicit;
        config.capabilities.cache_contract = Some(ProviderCacheContract {
            behavior: ProviderCacheBehavior::ExplicitBreakpoint { max_breakpoints: 4 },
            ..ProviderCacheContract::default()
        });
        let request =
            ProviderRequest::new(ModelId::new("claude-test"), vec![Message::system("stable")])
                .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 0));
        let payload = sent_payload_with_config(request, config)
            .await
            .expect("explicit contract is representable");
        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn explicit_resource_contract_is_disabled_before_anthropic_serialization() {
        let mut config = AnthropicConfig::new("http://x/v1", "claude-test");
        config.capabilities.prompt_cache = PromptCacheControl::ExplicitResource;
        config.capabilities.cache_contract = Some(ProviderCacheContract {
            behavior: ProviderCacheBehavior::ExplicitResource,
            resource_operations: [
                agent_runtime_core::provider::CacheResourceOperationKind::Inspect,
            ]
            .into_iter()
            .collect(),
            conformance: Some(SyntheticConformance::complete()),
            ..ProviderCacheContract::default()
        });
        let provider = AnthropicProvider::new(ReplayTransport::new(Vec::new()), config);
        let capabilities = provider
            .capabilities(&ModelId::new("claude-test"))
            .expect("configured model capabilities");
        assert_eq!(capabilities.prompt_cache, PromptCacheControl::None);
        let contract = capabilities.cache_contract.expect("normalized contract");
        assert_eq!(contract.behavior, ProviderCacheBehavior::Unsupported);
        assert!(contract.resource_operations.is_empty());
        assert!(contract.conformance.is_none());
    }

    #[tokio::test]
    async fn conflicting_implicit_contract_disables_anthropic_marker() {
        let mut config = AnthropicConfig::new("http://x/v1", "claude-test");
        config.capabilities.prompt_cache =
            agent_runtime_core::provider::PromptCacheControl::Explicit { max_breakpoints: 4 };
        config.capabilities.cache_contract = Some(ProviderCacheContract {
            behavior: ProviderCacheBehavior::ImplicitPrefix,
            ..ProviderCacheContract::default()
        });
        let request =
            ProviderRequest::new(ModelId::new("claude-test"), vec![Message::system("stable")])
                .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 0));
        let payload = sent_payload_with_config(request, config)
            .await
            .expect("implicit contract request is representable");
        assert!(payload["system"][0].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn stable_unsigned_reasoning_is_rejected_before_anthropic_io() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![Message::assistant(vec![ContentPart::Reasoning {
                text: "cannot replay".into(),
                redacted: false,
                signature: None,
                producer: None,
            }])],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 0, 1));
        let result =
            sent_payload_with_config(request, AnthropicConfig::new("http://x/v1", "claude-test"))
                .await;
        assert_eq!(
            result
                .expect_err("unsupported stable content must fail closed")
                .kind,
            ProviderErrorKind::BadRequest
        );
    }

    #[tokio::test]
    async fn stable_assistant_image_is_rejected_before_anthropic_io() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![Message::assistant(vec![ContentPart::Image {
                url: "https://example.test/image.png".into(),
                detail: None,
            }])],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 0, 1));
        let result =
            sent_payload_with_config(request, AnthropicConfig::new("http://x/v1", "claude-test"))
                .await;
        assert_eq!(
            result
                .expect_err("unsupported stable content must fail closed")
                .kind,
            ProviderErrorKind::BadRequest
        );
    }

    #[tokio::test]
    async fn stable_empty_message_cannot_shift_anthropic_marker_to_changing_tail() {
        let transport = ReplayTransport::new(vec![EMPTY_STREAM]);
        let provider = AnthropicProvider::new(
            transport,
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                // The planner's stable-message count describes this first
                // canonical lane; it must not be skipped just because the
                // adapter would render it as no message.
                Message::assistant(Vec::new()),
                Message::user("changing tail"),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 0, 1));
        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("empty stable content must fail closed");
        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert!(!provider.transport().was_called());
    }

    #[tokio::test]
    async fn stable_tool_result_with_elided_part_is_rejected_before_anthropic_io() {
        let transport = ReplayTransport::new(vec![EMPTY_STREAM]);
        let provider = AnthropicProvider::new(
            transport,
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![Message::tool_result(ToolResultBlock {
                call_id: ToolCallId::new("call-1"),
                name: "unsupported".into(),
                content: vec![ContentPart::Reasoning {
                    text: "not a tool-result wire block".into(),
                    redacted: false,
                    signature: None,
                    producer: None,
                }],
                is_error: false,
            })],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 0, 1));
        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("elided stable content must fail closed");
        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert!(!provider.transport().was_called());
    }

    #[tokio::test]
    async fn stable_system_content_that_would_be_elided_is_rejected_before_anthropic_io() {
        let transport = ReplayTransport::new(vec![EMPTY_STREAM]);
        let provider = AnthropicProvider::new(
            transport,
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message {
                    role: Role::System,
                    content: vec![ContentPart::Image {
                        url: "https://example.test/system.png".into(),
                        detail: None,
                    }],
                },
                Message::system("changing system tail"),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 0));
        let error = provider
            .stream(request, ctx())
            .await
            .err()
            .expect("elided stable system content must fail closed");
        assert_eq!(error.kind, ProviderErrorKind::BadRequest);
        assert!(!provider.transport().was_called());
    }

    #[tokio::test]
    async fn an_unrepresentable_changing_tail_does_not_move_a_stable_marker() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message::user("stable"),
                Message::assistant(vec![ContentPart::Image {
                    url: "https://example.test/image.png".into(),
                    detail: None,
                }]),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 0, 1));
        let payload = sent_payload(request).await;
        assert_eq!(
            payload["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(payload["messages"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn system_tools_and_required_fields_take_the_messages_shape() {
        let mut request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message::system("be terse"),
                Message::system("cite sources"),
                Message::user("hi"),
            ],
        );
        request.tools = vec![ToolSchema {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
        }];
        request.tool_choice = ToolChoice::Required;
        request.stop = vec!["END".into()];
        let payload = sent_payload(request).await;

        // The last system block carries the one cache breakpoint, which also
        // covers the tool schemas serialized ahead of it.
        assert_eq!(payload["system"][0]["type"], "text");
        assert_eq!(payload["system"][0]["text"], "be terse\n\ncite sources");
        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(
            payload["tools"][0].get("cache_control").is_none(),
            "a system breakpoint already covers the tools; a second would waste a slot"
        );
        assert_eq!(payload["max_tokens"], DEFAULT_MAX_OUTPUT_TOKENS);
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["messages"].as_array().unwrap().len(), 1);
        assert_eq!(payload["tools"][0]["name"], "read");
        assert_eq!(payload["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(payload["tool_choice"]["type"], "any");
        assert_eq!(payload["stop_sequences"][0], "END");
    }

    #[tokio::test]
    async fn reasoning_maps_to_adaptive_effort_or_budget() {
        let mut request =
            ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
        request.reasoning = Some(ReasoningConfig {
            effort: Some("high".into()),
            max_tokens: None,
        });
        let payload = sent_payload(request).await;
        assert_eq!(payload["thinking"]["type"], "adaptive");
        assert_eq!(payload["output_config"]["effort"], "high");

        let mut request =
            ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
        request.reasoning = Some(ReasoningConfig {
            effort: None,
            max_tokens: Some(2048),
        });
        let payload = sent_payload(request).await;
        assert_eq!(payload["thinking"]["type"], "enabled");
        assert_eq!(payload["thinking"]["budget_tokens"], 2048);
        assert!(payload.get("output_config").is_none());
    }

    #[tokio::test]
    async fn unset_thinking_block_binding_preserves_request_bytes_and_headers() {
        for (reasoning, expected_body) in [
            (
                ReasoningConfig {
                    effort: Some("high".into()),
                    max_tokens: None,
                },
                concat!(
                    r#"{"max_tokens":4096,"messages":[{"content":"hi","role":"user"}],"model":"claude-test","#,
                    r#""output_config":{"effort":"high"},"stream":true,"thinking":{"type":"adaptive"}}"#,
                ),
            ),
            (
                ReasoningConfig {
                    effort: None,
                    max_tokens: Some(2048),
                },
                concat!(
                    r#"{"max_tokens":4096,"messages":[{"content":"hi","role":"user"}],"model":"claude-test","#,
                    r#""stream":true,"thinking":{"budget_tokens":2048,"type":"enabled"}}"#,
                ),
            ),
        ] {
            for interleaved in [false, true] {
                let mut config = AnthropicConfig::new("http://x/v1", "claude-test")
                    .with_api_key(Secret::new("test-key"))
                    .with_extra_header("x-before", "keep");
                assert_eq!(config.thinking_block_binding, None);
                let mut expected_headers: Vec<(String, String)> = vec![
                    ("content-type".into(), "application/json".into()),
                    ("anthropic-version".into(), ANTHROPIC_VERSION.into()),
                    ("x-api-key".into(), "test-key".into()),
                    ("x-before".into(), "keep".into()),
                ];
                if interleaved {
                    config = config.with_interleaved_thinking();
                    expected_headers.push((
                        "anthropic-beta".into(),
                        concat!(
                            "interleaved-thinking-2025-05-14,",
                            "fine-grained-tool-streaming-2025-05-14",
                        )
                        .into(),
                    ));
                }
                config = config.with_extra_header("x-after", "keep");
                expected_headers.push(("x-after".into(), "keep".into()));
                let mut request =
                    ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
                request.reasoning = Some(reasoning.clone());
                let recorded = sent_request_with_config(request, config).await.unwrap();
                assert_eq!(recorded.body.as_slice(), expected_body.as_bytes());
                assert_eq!(recorded.headers, expected_headers);
            }
        }
    }

    #[tokio::test]
    async fn drop_block_binding_is_attached_to_adaptive_and_budget_thinking() {
        for (reasoning, expected_thinking, expected_output) in [
            (
                ReasoningConfig {
                    effort: Some("high".into()),
                    max_tokens: None,
                },
                json!({
                    "type": "adaptive",
                    "block_binding": {"prefix_mismatch_behavior": "drop_block"},
                }),
                Some(json!({"effort": "high"})),
            ),
            (
                ReasoningConfig {
                    effort: None,
                    max_tokens: Some(2048),
                },
                json!({
                    "type": "enabled",
                    "budget_tokens": 2048,
                    "block_binding": {"prefix_mismatch_behavior": "drop_block"},
                }),
                None,
            ),
        ] {
            for interleaved in [false, true] {
                let mut config = AnthropicConfig::new("http://x/v1", "claude-test")
                    .with_thinking_block_binding(ThinkingBlockBinding::DropBlock);
                let expected_beta = if interleaved {
                    config = config.with_interleaved_thinking();
                    concat!(
                        "interleaved-thinking-2025-05-14,",
                        "fine-grained-tool-streaming-2025-05-14,",
                        "thinking-binding-controls-2026-08-01",
                    )
                } else {
                    THINKING_BLOCK_BINDING_BETA
                };
                let mut request =
                    ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
                request.reasoning = Some(reasoning.clone());
                let recorded = sent_request_with_config(request, config).await.unwrap();
                let payload: Value = serde_json::from_slice(&recorded.body).unwrap();
                assert_eq!(payload["thinking"], expected_thinking);
                assert_eq!(payload.get("output_config"), expected_output.as_ref());
                assert_eq!(
                    recorded.headers,
                    vec![
                        ("content-type".into(), "application/json".into()),
                        ("anthropic-version".into(), ANTHROPIC_VERSION.into()),
                        ("anthropic-beta".into(), expected_beta.into()),
                    ]
                );
            }
        }
    }

    #[tokio::test]
    async fn thinking_block_binding_without_thinking_changes_nothing() {
        for reasoning in [
            None,
            Some(ReasoningConfig {
                effort: None,
                max_tokens: None,
            }),
        ] {
            for behavior in [ThinkingBlockBinding::Error, ThinkingBlockBinding::DropBlock] {
                let config = || {
                    AnthropicConfig::new("http://x/v1", "claude-test")
                        .with_interleaved_thinking()
                        .with_extra_header("X-Request-Tag", "preserved")
                };
                let mut request =
                    ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
                request.reasoning = reasoning.clone();
                let baseline = sent_request_with_config(request.clone(), config())
                    .await
                    .unwrap();
                let recorded = sent_request_with_config(
                    request,
                    config().with_thinking_block_binding(behavior),
                )
                .await
                .unwrap();
                assert_eq!(recorded.body, baseline.body);
                assert_eq!(recorded.headers, baseline.headers);
                let payload: Value = serde_json::from_slice(&recorded.body).unwrap();
                assert!(payload.get("thinking").is_none());
                assert!(!recorded.headers.iter().any(|(_, value)| {
                    value
                        .split(',')
                        .any(|beta| beta == THINKING_BLOCK_BINDING_BETA)
                }));
            }
        }
    }

    #[tokio::test]
    async fn default_thinking_models_carry_the_binding_without_a_reasoning_control() {
        let model = "claude-opus-5-5";
        let request = ProviderRequest::new(ModelId::new(model), vec![Message::user("hi")]);
        let unbound =
            sent_request_with_config(request.clone(), AnthropicConfig::new("http://x/v1", model))
                .await
                .unwrap();
        let payload: Value = serde_json::from_slice(&unbound.body).unwrap();
        assert!(payload.get("thinking").is_none(), "no binding, no change");

        let bound = sent_request_with_config(
            request.clone(),
            AnthropicConfig::new("http://x/v1", model)
                .with_thinking_block_binding(ThinkingBlockBinding::DropBlock),
        )
        .await
        .unwrap();
        let payload: Value = serde_json::from_slice(&bound.body).unwrap();
        assert_eq!(
            payload["thinking"],
            json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}})
        );
        assert!(payload.get("output_config").is_none());
        assert!(bound.headers.iter().any(|(name, value)| {
            name == "anthropic-beta"
                && value
                    .split(',')
                    .any(|beta| beta == THINKING_BLOCK_BINDING_BETA)
        }));

        let mut forced = request;
        forced.tools = vec![ToolSchema {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
        }];
        forced.tool_choice = ToolChoice::Required;
        let recorded = sent_request_with_config(
            forced,
            AnthropicConfig::new("http://x/v1", model)
                .with_thinking_block_binding(ThinkingBlockBinding::DropBlock),
        )
        .await
        .unwrap();
        let payload: Value = serde_json::from_slice(&recorded.body).unwrap();
        assert!(
            payload.get("thinking").is_none(),
            "forced tool choice stays unbound"
        );
    }

    #[test]
    fn default_thinking_is_inferred_from_the_model_family() {
        for model in [
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-mythos-5-1",
        ] {
            assert!(model_thinks_by_default(model), "{model}");
        }
        for model in ["claude-opus-4-8", "claude-haiku-4-5", "claude-test"] {
            assert!(!model_thinks_by_default(model), "{model}");
        }
    }

    #[tokio::test]
    async fn thinking_block_binding_error_serializes_as_error() {
        assert_eq!(
            serde_json::to_string(&ThinkingBlockBinding::Error).unwrap(),
            r#""error""#
        );
        let mut request =
            ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
        request.reasoning = Some(ReasoningConfig {
            effort: Some("high".into()),
            max_tokens: None,
        });
        let payload = sent_payload_with_config(
            request,
            AnthropicConfig::new("http://x/v1", "claude-test")
                .with_thinking_block_binding(ThinkingBlockBinding::Error),
        )
        .await
        .unwrap();
        assert_eq!(
            payload["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "error"
        );
    }

    #[tokio::test]
    async fn beta_headers_merge_case_insensitively_in_first_seen_order() {
        for binding in [None, Some(ThinkingBlockBinding::DropBlock)] {
            let mut config = AnthropicConfig::new("http://x/v1", "claude-test")
                .with_extra_header("X-Before", "first")
                .with_extra_header(
                    "AnThRoPiC-BeTa",
                    " host-beta, interleaved-thinking-2025-05-14,host-beta,, ",
                )
                .with_extra_header("X-Middle", "second")
                .with_interleaved_thinking()
                .with_extra_header(
                    "ANTHROPIC-BETA",
                    concat!(
                        " fine-grained-tool-streaming-2025-05-14, second-beta, ",
                        "thinking-binding-controls-2026-08-01,",
                        "thinking-binding-controls-2026-08-01 ",
                    ),
                )
                .with_extra_header("X-After", "third");
            if let Some(behavior) = binding {
                config = config.with_thinking_block_binding(behavior);
            }
            let mut request =
                ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
            request.reasoning = Some(ReasoningConfig {
                effort: Some("high".into()),
                max_tokens: None,
            });
            let recorded = sent_request_with_config(request, config).await.unwrap();
            assert_eq!(
                recorded.headers,
                vec![
                    ("content-type".into(), "application/json".into()),
                    ("anthropic-version".into(), ANTHROPIC_VERSION.into()),
                    ("X-Before".into(), "first".into()),
                    (
                        "AnThRoPiC-BeTa".into(),
                        concat!(
                            "host-beta,interleaved-thinking-2025-05-14,",
                            "fine-grained-tool-streaming-2025-05-14,second-beta,",
                            "thinking-binding-controls-2026-08-01",
                        )
                        .into(),
                    ),
                    ("X-Middle".into(), "second".into()),
                    ("X-After".into(), "third".into()),
                ]
            );
        }
    }

    #[tokio::test]
    async fn tool_round_trip_replays_calls_results_and_result_images() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message::user("screenshot the page"),
                Message::assistant(vec![
                    ContentPart::Reasoning {
                        text: "unsigned and therefore unreplayable".into(),
                        redacted: false,
                        signature: None,
                        producer: None,
                    },
                    ContentPart::Reasoning {
                        text: "signed thought".into(),
                        redacted: false,
                        signature: Some("sig-1".into()),
                        producer: None,
                    },
                    ContentPart::text("taking it"),
                    ContentPart::ToolCall(ToolCall {
                        id: ToolCallId::new("c1"),
                        name: "screenshot".into(),
                        arguments: json!({"page": 1}),
                    }),
                ]),
                Message::tool_result(ToolResultBlock {
                    call_id: ToolCallId::new("c1"),
                    name: "screenshot".into(),
                    content: vec![
                        ContentPart::text("captured"),
                        ContentPart::Image {
                            url: "data:image/png;base64,BBBB".into(),
                            detail: None,
                        },
                    ],
                    is_error: false,
                }),
            ],
        );
        let payload = sent_payload(request).await;
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);

        let assistant = messages[1]["content"].as_array().unwrap();
        assert_eq!(assistant.len(), 3, "unsigned thinking is omitted");
        assert_eq!(assistant[0]["type"], "thinking");
        assert_eq!(assistant[0]["signature"], "sig-1");
        assert_eq!(assistant[1]["type"], "text");
        assert_eq!(assistant[2]["type"], "tool_use");
        assert_eq!(assistant[2]["id"], "c1");
        assert_eq!(assistant[2]["input"]["page"], 1);

        assert_eq!(messages[2]["role"], "user");
        let result = &messages[2]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "c1");
        assert!(result.get("is_error").is_none());
        assert_eq!(result["content"][0]["type"], "text");
        assert_eq!(result["content"][1]["type"], "image");
        assert_eq!(result["content"][1]["source"]["media_type"], "image/png");
    }

    #[tokio::test]
    async fn auth_and_version_headers_reach_the_messages_endpoint() {
        let transport = ReplayTransport::new(vec![EMPTY_STREAM]);
        let mut config = AnthropicConfig::new("http://x/v1/", "claude-test");
        config.api_key = Some(Secret::new("sk-test"));
        let provider = AnthropicProvider::new(transport, config);
        let request = ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
        collect(provider.stream(request, ctx()).await.unwrap()).await;

        let recorded = provider.transport().recorded();
        assert_eq!(recorded.url, "http://x/v1/messages");
        assert!(
            recorded
                .headers
                .iter()
                .any(|(k, v)| k == "x-api-key" && v == "sk-test")
        );
        assert!(
            recorded
                .headers
                .iter()
                .any(|(k, v)| k == "anthropic-version" && v == ANTHROPIC_VERSION)
        );
        assert!(!recorded.headers.iter().any(|(k, _)| k == "authorization"));
    }

    #[tokio::test]
    async fn parses_text_thinking_tools_usage_and_finish() {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,",
            "\"cache_read_input_tokens\":4,\"cache_creation_input_tokens\":2}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,",
            "\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,",
            "\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,",
            "\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,",
            "\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,",
            "\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,",
            "\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,",
            "\"content_block\":{\"type\":\"tool_use\",\"id\":\"c1\",\"name\":\"read\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,",
            "\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"p\\\":\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,",
            "\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"1}\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},",
            "\"usage\":{\"output_tokens\":7}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let provider = AnthropicProvider::new(
            ReplayTransport::new(vec![sse]),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let request = ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
        let events = collect(provider.stream(request, ctx()).await.unwrap()).await;

        let text: String = events
            .iter()
            .filter_map(|e| match e {
                ProviderStreamEvent::TextDelta { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello");

        let reasoning: String = events
            .iter()
            .filter_map(|e| match e {
                ProviderStreamEvent::ReasoningDelta {
                    text,
                    redacted: false,
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, "hmm");
        assert!(
            events.iter().any(|e| matches!(
                e,
                ProviderStreamEvent::ReasoningDelta {
                    signature: Some(signature),
                    ..
                } if signature == "sig"
            )),
            "the signature_delta seals the thinking block"
        );

        let fragments: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ProviderStreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_fragment,
                } => Some((*index, id.clone(), name.clone(), arguments_fragment.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            fragments[0],
            (2, Some("c1".into()), Some("read".into()), String::new())
        );
        let assembled: String = fragments.iter().map(|f| f.3.as_str()).collect();
        assert_eq!(assembled, "{\"p\":1}");

        assert!(events.iter().any(|e| matches!(
            e,
            ProviderStreamEvent::CacheObservation {
                read_tokens: Some(4),
                write_tokens: Some(2),
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderStreamEvent::Finish {
                reason: FinishReason::ToolCalls
            }
        )));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ProviderStreamEvent::Usage { .. }))
                .count(),
            2,
            "one input usage at message_start, one output usage at message_delta"
        );
    }

    #[tokio::test]
    async fn cache_observation_preserves_zero_write_and_omission_independently() {
        let cases = [
            (
                "zero-read",
                "\"input_tokens\":10,\"cache_read_input_tokens\":0",
                Some(0),
                None,
                0,
                0,
            ),
            ("omitted", "\"input_tokens\":10", None, None, 0, 0),
            (
                "write-only",
                "\"input_tokens\":10,\"cache_creation_input_tokens\":3",
                None,
                Some(3),
                0,
                3,
            ),
        ];

        for (name, usage, expected_read, expected_write, cached, written) in cases {
            let sse = format!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{{usage}}}}}}}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":2}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            );
            let provider = AnthropicProvider::new(
                ReplayTransport::new(vec![sse.as_str()]),
                AnthropicConfig::new("http://x/v1", "claude-test"),
            );
            let events = collect(
                provider
                    .stream(
                        ProviderRequest::new(
                            ModelId::new("claude-test"),
                            vec![Message::user("hi")],
                        ),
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
    async fn overloaded_error_event_is_terminal_and_retryable() {
        let sse = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,",
            "\"delta\":{\"type\":\"text_delta\",\"text\":\"par\"}}\n\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",",
            "\"message\":\"Overloaded\"}}\n\n",
        );
        let provider = AnthropicProvider::new(
            ReplayTransport::new(vec![sse]),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let request = ProviderRequest::new(ModelId::new("claude-test"), vec![]);
        let events = collect(provider.stream(request, ctx()).await.unwrap()).await;

        assert!(matches!(
            events.last(),
            Some(ProviderStreamEvent::Error {
                error: ProviderError {
                    kind: ProviderErrorKind::Server,
                    retryable: true,
                    ..
                }
            })
        ));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ProviderStreamEvent::Finish { .. }))
        );
    }

    #[tokio::test]
    async fn unknown_events_and_pings_are_ignored_not_fatal() {
        let sse = concat!(
            "event: ping\n",
            "data: {\"type\":\"ping\"}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,",
            "\"content_block\":{\"type\":\"future_block\",\"mystery\":true}}\n\n",
            "event: some_future_event\n",
            "data: {\"type\":\"some_future_event\",\"payload\":{}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,",
            "\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let provider = AnthropicProvider::new(
            ReplayTransport::new(vec![sse]),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let request = ProviderRequest::new(ModelId::new("claude-test"), vec![]);
        let events = collect(provider.stream(request, ctx()).await.unwrap()).await;

        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderStreamEvent::TextDelta { text } if text == "ok"))
        );
        assert!(matches!(
            events.last(),
            Some(ProviderStreamEvent::Finish {
                reason: FinishReason::Stop
            })
        ));
    }

    #[tokio::test]
    async fn tools_carry_the_breakpoint_when_there_is_no_system_block() {
        let mut request =
            ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
        request.tools = vec![ToolSchema {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
        }];
        let payload = sent_payload(request).await;
        assert_eq!(payload["tools"][0]["cache_control"]["type"], "ephemeral");
        assert!(payload.get("system").is_none());
    }

    #[tokio::test]
    async fn a_request_with_nothing_stable_carries_no_breakpoint() {
        let request = ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("hi")]);
        let payload = sent_payload(request).await;
        assert!(payload.get("tools").is_none());
        assert!(payload.get("system").is_none());
        assert!(!payload.to_string().contains("cache_control"));
    }

    #[tokio::test]
    async fn an_exact_identity_without_a_stable_prefix_carries_no_breakpoint() {
        let identity = CacheIdentity::legacy(
            Fingerprint::of("profile"),
            "anthropic",
            ModelId::new("claude-test"),
            std::iter::empty(),
            PromptCacheControl::Explicit { max_breakpoints: 4 },
        );
        let payload = sent_payload(
            ProviderRequest::new(ModelId::new("claude-test"), vec![Message::system("tail")])
                .with_cache_identity(identity),
        )
        .await;
        assert!(payload["system"][0].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn cache_breakpoint_terminates_before_a_changing_message_tail() {
        let identity = CacheIdentity::legacy(
            Fingerprint::of("profile"),
            "anthropic",
            ModelId::new("claude-test"),
            [CacheIdentityFragment::new(
                "system",
                Fingerprint::of("stable instructions"),
            )],
            PromptCacheControl::Explicit { max_breakpoints: 4 },
        );
        let first = sent_payload(
            ProviderRequest::new(
                ModelId::new("claude-test"),
                vec![
                    Message::system("stable instructions"),
                    Message::system("tail-a"),
                ],
            )
            .with_cache_identity(identity.clone()),
        )
        .await;
        let second = sent_payload(
            ProviderRequest::new(
                ModelId::new("claude-test"),
                vec![
                    Message::system("stable instructions"),
                    Message::system("tail-b"),
                ],
            )
            .with_cache_identity(identity),
        )
        .await;

        assert_eq!(first["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(second["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(first["system"][0]["text"], second["system"][0]["text"]);
        assert_eq!(first["system"][1]["text"], "tail-a");
        assert_eq!(second["system"][1]["text"], "tail-b");
        assert!(first["system"][1].get("cache_control").is_none());
        assert!(second["system"][1].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn an_authoritative_boundary_separates_stable_and_no_cache_instructions() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message::system("stable instructions"),
                Message::system("do not cache"),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 0));
        let payload = sent_payload(request).await;

        assert_eq!(payload["system"][0]["text"], "stable instructions");
        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(payload["system"][1]["text"], "do not cache");
        assert!(payload["system"][1].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn an_authoritative_boundary_marks_stable_history_before_an_ephemeral_tail() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message::user("stable history"),
                Message::user("current input"),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 0, 1));
        let payload = sent_payload(request).await;

        assert_eq!(
            payload["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            payload["messages"][0]["content"][0]["text"],
            "stable history"
        );
        assert_eq!(payload["messages"][1]["content"], "current input");
    }

    #[tokio::test]
    async fn rolling_ephemeral_boundary_marks_active_conversation_before_tail_context() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message::system("stable system"),
                Message::user("fix bug"),
                Message::assistant(vec![
                    ContentPart::Reasoning {
                        text: "thinking".into(),
                        redacted: false,
                        signature: Some("sig-1".into()),
                        producer: None,
                    },
                    ContentPart::ToolCall(ToolCall {
                        id: ToolCallId::new("call-1"),
                        name: "read".into(),
                        arguments: json!({"path": "a.rs"}),
                    }),
                ]),
                Message::tool_result(ToolResultBlock {
                    call_id: ToolCallId::new("call-1"),
                    name: "read".into(),
                    content: vec![ContentPart::text("file contents")],
                    is_error: false,
                }),
                Message::user("TailContext budget notice"),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 0).with_ephemeral_message_count(3));

        let payload = sent_payload(request).await;

        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            payload["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            payload["messages"][3]["content"], "TailContext budget notice",
            "TailContext after ephemeral_message_count must remain unmarked"
        );
    }

    #[tokio::test]
    async fn single_breakpoint_contract_omits_rolling_ephemeral_marker() {
        let mut config = AnthropicConfig::new("http://x/v1", "claude-test");
        config.capabilities.prompt_cache =
            agent_runtime_core::provider::PromptCacheControl::Explicit { max_breakpoints: 1 };
        config.capabilities.cache_contract = Some(ProviderCacheContract {
            behavior: ProviderCacheBehavior::ExplicitBreakpoint { max_breakpoints: 1 },
            ..ProviderCacheContract::default()
        });
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message::system("stable system"),
                Message::user("u1"),
                Message::assistant(vec![ContentPart::text("a1")]),
                Message::user("u2"),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 0).with_ephemeral_message_count(3));

        let payload = sent_payload_with_config(request, config)
            .await
            .expect("single-breakpoint request succeeds");

        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(payload["messages"][2]["content"], "u2");
    }

    #[test]
    fn mark_message_skips_thinking_blocks() {
        let mut thinking_only = json!({
            "role": "assistant",
            "content": [{"type": "thinking", "thinking": "x", "signature": "s"}]
        });
        assert!(!mark_message(&mut thinking_only));
        assert!(thinking_only["content"][0].get("cache_control").is_none());

        let mut text_then_thinking = json!({
            "role": "assistant",
            "content": [
                {"type": "text", "text": "answer"},
                {"type": "redacted_thinking", "data": "abc"}
            ]
        });
        assert!(mark_message(&mut text_then_thinking));
        assert_eq!(
            text_then_thinking["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(
            text_then_thinking["content"][1]
                .get("cache_control")
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_authoritative_boundary_marks_system_after_stable_tools() {
        let mut request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![Message::system("stable system")],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(1, 1, 0));
        request.tools = vec![ToolSchema {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
        }];
        let payload = sent_payload(request).await;

        assert!(payload["tools"][0].get("cache_control").is_none());
        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
    }

    #[tokio::test]
    async fn a_changing_tool_keeps_the_marker_before_later_wire_lanes() {
        let mut request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![Message::system("stable system")],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(1, 0, 0));
        request.tools = vec![
            ToolSchema {
                name: "stable".into(),
                description: "stable schema".into(),
                input_schema: json!({"type": "object"}),
            },
            ToolSchema {
                name: "changing".into(),
                description: "changing schema".into(),
                input_schema: json!({"type": "object"}),
            },
        ];
        let payload = sent_payload(request).await;

        assert_eq!(payload["tools"][0]["cache_control"]["type"], "ephemeral");
        assert!(payload["tools"][1].get("cache_control").is_none());
        assert!(payload["system"][0].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn a_changing_system_tail_forces_the_authoritative_boundary_to_stay_unmarked() {
        let request = ProviderRequest::new(
            ModelId::new("claude-test"),
            vec![
                Message::user("stable history"),
                Message::system("changing system"),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::default());
        let payload = sent_payload(request).await;

        assert!(!payload.to_string().contains("cache_control"));
        assert!(payload.get("system").is_none());
        assert_eq!(
            payload["messages"][0]["content"][1]["text"],
            "<system-reminder>\nchanging system\n</system-reminder>"
        );
    }

    fn tool_loop_with_note(model: &str, note: &str) -> ProviderRequest {
        ProviderRequest::new(
            ModelId::new(model),
            vec![
                Message::system("stable system"),
                Message::user("earlier question"),
                Message::assistant(vec![ContentPart::text("earlier answer")]),
                Message::user("fix bug"),
                Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                    id: ToolCallId::new("call-1"),
                    name: "read".into(),
                    arguments: json!({"path": "a.rs"}),
                })]),
                Message::tool_result(ToolResultBlock {
                    call_id: ToolCallId::new("call-1"),
                    name: "read".into(),
                    content: vec![ContentPart::text("file contents")],
                    is_error: false,
                }),
                Message::system(note),
            ],
        )
        // Planner output for sealed history plus an in-place note: the
        // stable prefix ends at the earlier answer, the rolling marker at
        // the tool result.
        .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 2).with_ephemeral_message_count(5))
    }

    #[tokio::test]
    async fn a_closing_note_is_a_mid_conversation_system_message_after_the_markers() {
        let model = "claude-opus-5-5";
        let payload = sent_payload_with_config(
            tool_loop_with_note(model, "2,000 tokens left"),
            AnthropicConfig::new("http://x/v1", model),
        )
        .await
        .expect("representable");

        assert_eq!(payload["system"].as_array().unwrap().len(), 1);
        assert_eq!(payload["system"][0]["text"], "stable system");
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 6);
        assert_eq!(
            messages[1]["content"][0]["cache_control"]["type"], "ephemeral",
            "the stable prefix marker stays on sealed history"
        );
        assert_eq!(messages[4]["content"][0]["type"], "tool_result");
        assert_eq!(
            messages[4]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            messages[5],
            json!({"role": "system", "content": "2,000 tokens left"})
        );
    }

    #[tokio::test]
    async fn a_closing_note_is_a_reminder_where_system_messages_are_not_accepted() {
        let model = "claude-sonnet-5";
        let payload = sent_payload_with_config(
            tool_loop_with_note(model, "2,000 tokens left"),
            AnthropicConfig::new("http://x/v1", model),
        )
        .await
        .expect("representable");

        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        let blocks = messages[4]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            blocks[1],
            json!({"type": "text", "text": "<system-reminder>\n2,000 tokens left\n</system-reminder>"})
        );
        assert_eq!(payload["system"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_host_can_override_mid_conversation_system_support() {
        let model = "claude-opus-5-5";
        let payload = sent_payload_with_config(
            tool_loop_with_note(model, "note"),
            AnthropicConfig::new("http://x/v1", model).with_mid_conversation_system(false),
        )
        .await
        .expect("representable");
        assert_eq!(payload["messages"].as_array().unwrap().len(), 5);
        assert_eq!(
            payload["messages"][4]["content"][1]["text"],
            "<system-reminder>\nnote\n</system-reminder>"
        );
    }

    #[tokio::test]
    async fn consecutive_closing_notes_merge_into_one_system_message() {
        let model = "claude-opus-5-5";
        let mut request = tool_loop_with_note(model, "plan: step 2 pending");
        request.messages.push(Message::system("2,000 tokens left"));
        let payload = sent_payload_with_config(request, AnthropicConfig::new("http://x/v1", model))
            .await
            .expect("representable");
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 6);
        assert_eq!(
            messages[5],
            json!({"role": "system", "content": "plan: step 2 pending\n\n2,000 tokens left"})
        );
    }

    #[tokio::test]
    async fn a_note_after_an_assistant_message_becomes_a_user_reminder() {
        let model = "claude-opus-5-5";
        let request = ProviderRequest::new(
            ModelId::new(model),
            vec![
                Message::system("stable system"),
                Message::user("question"),
                Message::assistant(vec![ContentPart::text("answer")]),
                Message::system("continue the goal"),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 2));
        let payload = sent_payload_with_config(request, AnthropicConfig::new("http://x/v1", model))
            .await
            .expect("representable");
        assert_eq!(payload["system"].as_array().unwrap().len(), 1);
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            messages[2],
            json!({"role": "user", "content": [{
                "type": "text",
                "text": "<system-reminder>\ncontinue the goal\n</system-reminder>",
            }]}),
            "a request may not end with an assistant message"
        );
    }

    #[tokio::test]
    async fn a_system_note_between_user_messages_joins_the_first_one() {
        let model = "claude-opus-5-5";
        let request = ProviderRequest::new(
            ModelId::new(model),
            vec![
                Message::user("question"),
                Message::system("in-place note"),
                Message::user("follow-up"),
            ],
        );
        let payload = sent_payload_with_config(request, AnthropicConfig::new("http://x/v1", model))
            .await
            .expect("representable");
        assert!(payload.get("system").is_none());
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0]["content"],
            json!([
                {"type": "text", "text": "question"},
                {"type": "text", "text": "<system-reminder>\nin-place note\n</system-reminder>"},
            ])
        );
        assert_eq!(messages[1]["content"], "follow-up");
    }

    #[tokio::test]
    async fn a_note_renders_the_same_bytes_closing_and_in_history() {
        for model in ["claude-opus-5-5", "claude-sonnet-5"] {
            let closing = tool_loop_with_note(model, "2,000 tokens left")
                .with_cache_boundary(ProviderCacheBoundary::default());
            let mut next = closing.clone();
            next.messages
                .push(Message::assistant(vec![ContentPart::text("done")]));
            next.messages.push(Message::user("thanks"));
            let first =
                sent_payload_with_config(closing, AnthropicConfig::new("http://x/v1", model))
                    .await
                    .expect("representable");
            let second = sent_payload_with_config(next, AnthropicConfig::new("http://x/v1", model))
                .await
                .expect("representable");
            let first = first["messages"].as_array().unwrap();
            let second = second["messages"].as_array().unwrap();
            assert_eq!(&second[..first.len()], &first[..], "{model}");
            assert_eq!(second[first.len()]["role"], "assistant", "{model}");
        }
    }

    #[tokio::test]
    async fn a_note_after_a_tool_use_follows_its_tool_results() {
        let model = "claude-opus-5-5";
        let request = ProviderRequest::new(
            ModelId::new(model),
            vec![
                Message::user("fix bug"),
                Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                    id: ToolCallId::new("call-1"),
                    name: "read".into(),
                    arguments: json!({"path": "a.rs"}),
                })]),
                Message::system("between call and result"),
                Message::tool_result(ToolResultBlock {
                    call_id: ToolCallId::new("call-1"),
                    name: "read".into(),
                    content: vec![ContentPart::text("file contents")],
                    is_error: false,
                }),
            ],
        );
        let payload = sent_payload_with_config(request, AnthropicConfig::new("http://x/v1", model))
            .await
            .expect("representable");
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        let blocks = messages[2]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "tool_result", "tool results come first");
        assert_eq!(
            blocks[1]["text"],
            "<system-reminder>\nbetween call and result\n</system-reminder>"
        );
    }

    #[tokio::test]
    async fn markers_follow_canonical_positions_past_in_place_notes() {
        let model = "claude-opus-5-5";
        let request = ProviderRequest::new(
            ModelId::new(model),
            vec![
                Message::system("stable system"),
                Message::user("earlier question"),
                Message::system("sent note"),
                Message::assistant(vec![ContentPart::text("earlier answer")]),
                Message::user("fix bug"),
                Message::system("second note"),
                Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                    id: ToolCallId::new("call-1"),
                    name: "read".into(),
                    arguments: json!({"path": "a.rs"}),
                })]),
                Message::tool_result(ToolResultBlock {
                    call_id: ToolCallId::new("call-1"),
                    name: "read".into(),
                    content: vec![ContentPart::text("file contents")],
                    is_error: false,
                }),
            ],
        )
        .with_cache_boundary(ProviderCacheBoundary::new(0, 1, 2).with_ephemeral_message_count(5));
        let payload = sent_payload_with_config(request, AnthropicConfig::new("http://x/v1", model))
            .await
            .expect("representable");
        let messages = payload["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            vec![
                "user",
                "system",
                "assistant",
                "user",
                "system",
                "assistant",
                "user"
            ]
        );
        // The stable marker lands on the sealed answer (canonical message 2).
        assert_eq!(
            messages[2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(!messages[1].to_string().contains("cache_control"));
        assert!(!messages[4].to_string().contains("cache_control"));
        // The rolling marker lands on the tool result, the newest message.
        assert_eq!(
            messages[6]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(payload["system"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn mid_conversation_system_support_is_inferred_from_the_model_family() {
        for model in [
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-fable-5-2",
            "claude-mythos-5-1",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "us.anthropic.claude-opus-5-5-v1",
        ] {
            assert!(model_accepts_mid_conversation_system(model), "{model}");
        }
        for model in [
            "claude-sonnet-5",
            "claude-opus-4-7",
            "claude-haiku-4-5",
            "claude-test",
            "glm-5.3",
        ] {
            assert!(!model_accepts_mid_conversation_system(model), "{model}");
        }
    }

    #[test]
    fn the_anthropic_contract_declares_in_place_trailing_system() {
        let provider = AnthropicProvider::new(
            ReplayTransport::new(Vec::new()),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let capabilities = provider
            .capabilities(&ModelId::new("claude-test"))
            .expect("configured model capabilities");
        assert_eq!(
            capabilities.cache_contract().trailing_system,
            TrailingSystemPlacement::InPlace
        );
    }

    #[tokio::test]
    async fn redacted_thinking_streams_as_redacted_reasoning() {
        let sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,",
            "\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"ENCRYPTED\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let provider = AnthropicProvider::new(
            ReplayTransport::new(vec![sse]),
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let request = ProviderRequest::new(ModelId::new("claude-test"), vec![]);
        let events = collect(provider.stream(request, ctx()).await.unwrap()).await;

        assert!(events.iter().any(|e| matches!(
            e,
            ProviderStreamEvent::ReasoningDelta {
                text,
                redacted: true,
                ..
            } if text == "ENCRYPTED"
        )));
    }

    #[test]
    fn data_uris_split_and_other_urls_pass_through() {
        assert_eq!(
            image_source("data:image/jpeg;base64,QUJD"),
            json!({"type": "base64", "media_type": "image/jpeg", "data": "QUJD"})
        );
        // A malformed data URI is forwarded as a URL so the server names the
        // problem instead of the adapter guessing at one.
        assert_eq!(
            image_source("data:image/png,not-base64")["type"],
            json!("url")
        );
        assert_eq!(
            image_source("https://example.test/a.png"),
            json!({"type": "url", "url": "https://example.test/a.png"})
        );
    }

    #[test]
    fn anthropic_config_preset_and_builders() {
        let cfg = AnthropicConfig::anthropic("claude-3-7-sonnet-20250219")
            .with_api_key(Secret::new("test-key"))
            .with_interleaved_thinking();

        assert_eq!(cfg.base_url, "https://api.anthropic.com/v1");
        assert_eq!(cfg.model.as_str(), "claude-3-7-sonnet-20250219");
        assert_eq!(cfg.api_key.as_ref().map(|s| s.expose()), Some("test-key"));
        assert!(cfg.extra_headers.contains(&(
            "anthropic-beta".to_string(),
            "interleaved-thinking-2025-05-14,fine-grained-tool-streaming-2025-05-14".to_string()
        )));
    }
    #[tokio::test]
    async fn hosted_search_tool_serialization_is_optional_and_preserves_the_cap() {
        let request =
            ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("search")]);
        assert!(sent_payload(request.clone()).await.get("tools").is_none());
        for max_uses in [None, Some(5)] {
            let request = request
                .clone()
                .with_hosted_tools(vec![HostedTool::WebSearch { max_uses }]);
            let payload = sent_payload(request).await;
            let mut expected = json!({"type":"web_search_20250305","name":"web_search"});
            if let Some(cap) = max_uses {
                expected["max_uses"] = json!(cap);
            }
            // A legacy request may mark its last tool as the cache breakpoint.
            let mut tool = payload["tools"][0].clone();
            tool.as_object_mut().unwrap().remove("cache_control");
            assert_eq!(tool, expected);
        }
    }

    #[tokio::test]
    async fn hosted_search_stream_renders_citations_and_prefers_reported_counts() {
        for reported in [None, Some(4), Some(0)] {
            let mut usage = json!({"output_tokens":3});
            if let Some(count) = reported {
                usage["server_tool_use"] = json!({"web_search_requests":count});
            }
            let frames = [
                json!({"type":"message_start","message":{"usage":{"input_tokens":2}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"opaque-search-id","name":"web_search","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"rust docs\"}"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"opaque-search-id","content":[{"type":"web_search_result","title":"Rust","url":"https://rust.test","encrypted_content":"encrypted-canary"}]}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Rust works."}}),
                json!({"type":"content_block_delta","index":2,"delta":{"type":"citations_delta","citation":{"type":"web_search_result_location","url":"https://rust.test","title":"Rust","cited_text":"Rust"}}}),
                json!({"type":"content_block_delta","index":2,"delta":{"type":"citations_delta","citation":{"type":"web_search_result_location","url":"https://rust.test","title":"Rust","cited_text":"works"}}}),
                json!({"type":"content_block_stop","index":2}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":usage}),
                json!({"type":"message_stop"}),
            ];
            let body = frames
                .iter()
                .map(|frame| format!("data: {frame}\n\n"))
                .collect::<String>();
            let provider = AnthropicProvider::new(
                ReplayTransport::new(vec![&body]),
                AnthropicConfig::new("http://x/v1", "claude-test"),
            );
            let events = collect(
                provider
                    .stream(
                        ProviderRequest::new(
                            ModelId::new("claude-test"),
                            vec![Message::user("search")],
                        )
                        .with_hosted_tools(vec![HostedTool::WebSearch { max_uses: Some(5) }]),
                        ctx(),
                    )
                    .await
                    .unwrap(),
            )
            .await;
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderStreamEvent::Error { .. })),
                "{events:?}"
            );
            assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::HostedSearch { action: None, query: Some(query), sources } if query == "rust docs" && sources[0].url == "https://rust.test")));
            assert!(events.iter().any(|event| matches!(event, ProviderStreamEvent::TextDelta { text } if text == "Rust [Rust](https://rust.test) works.")));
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
            let serialized = serde_json::to_string(&events).unwrap();
            for opaque in [
                "opaque-search-id",
                "encrypted-canary",
                "server_tool_use",
                "web_search_tool_result",
            ] {
                assert!(!serialized.contains(opaque));
            }
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderStreamEvent::ToolCallDelta { .. }))
            );
        }
    }

    #[test]
    fn hosted_search_disabled_errors_have_one_stable_classification() {
        for message in [
            "Web search is not enabled for your organization",
            "web_search_20250305 is not available for this account",
            "web_search is disabled",
        ] {
            let error = map_error(
                WireError {
                    kind: Some("invalid_request_error".into()),
                    message: Some(message.into()),
                    retry_after_ms: None,
                },
                &RequestCredentials::default(),
            );
            assert_eq!(error.kind, ProviderErrorKind::Unsupported);
            assert_eq!(
                error.message,
                "hosted web search is not enabled for this account"
            );
        }
        let mut state = StreamState::default();
        let mut events = Vec::new();
        event_to_events(decode_event(r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","name":"web_search","id":"s","input":{"query":"q"}}}"#).unwrap(), &mut state, &mut events).unwrap();
        let error = event_to_events(decode_event(r#"{"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"s","content":{"type":"web_search_tool_result_error","error_code":"unavailable"}}}"#).unwrap(), &mut state, &mut events).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Unsupported);
        assert_eq!(
            error.message,
            "hosted web search is not enabled for this account"
        );
    }

    #[tokio::test]
    async fn hosted_search_disabled_http_json_is_classified_before_sse_parsing() {
        #[derive(Debug)]
        struct RejectedTransport;
        #[async_trait]
        impl HttpTransport for RejectedTransport {
            async fn post_stream(
                &self,
                _: HttpRequest,
            ) -> Result<crate::transport::ByteStream, ProviderError> {
                unreachable!()
            }
            async fn post_response(
                &self,
                _: HttpRequest,
            ) -> Result<crate::transport::HttpResponse, ProviderError> {
                Ok(crate::transport::HttpResponse { status: 400, headers: Vec::new(), body: Box::pin(futures_util::stream::iter([Ok(br#"{"error":{"type":"invalid_request_error","message":"Web search is not enabled for your organization"}}"#.to_vec())])) })
            }
        }
        let provider = AnthropicProvider::new(
            RejectedTransport,
            AnthropicConfig::new("http://x/v1", "claude-test"),
        );
        let error = provider
            .stream(
                ProviderRequest::new(ModelId::new("claude-test"), vec![Message::user("search")])
                    .with_hosted_tools(vec![HostedTool::WebSearch { max_uses: None }]),
                ctx(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind, ProviderErrorKind::Unsupported);
        assert_eq!(
            error.message,
            "hosted web search is not enabled for this account"
        );
    }
    #[test]
    fn hosted_search_citation_quotes_need_not_match_generated_text() {
        let citation = json!({"type":"web_search_result_location", "url":"https://rust.test", "cited_text":"a passage from the source document"});
        let (end, source) = text_citation("An answer.", &citation).unwrap();
        assert_eq!(
            super::super::hosted::render(
                "An answer.",
                vec![(end, source)],
                &mut std::collections::BTreeSet::new()
            ),
            "An answer. [rust.test](https://rust.test)"
        );
    }
}
