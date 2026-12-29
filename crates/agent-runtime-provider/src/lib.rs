//! Provider adapters and retry helpers for the shared agent runtime.
//!
//! `agent-runtime-provider` owns the reusable **provider mechanism**: the
//! injectable HTTP transport, SSE frame normalization, OpenAI-compatible chunk
//! mapping onto the neutral [`agent_runtime_core::provider`] vocabulary, a
//! deterministic scriptable fake, and the retryability/backoff classifier the
//! agent loop uses to record every attempt.
//!
//! It injects all adapter network I/O through
//! [`transport::HttpTransport`], so every adapter is fully offline-testable. It
//! offers an optional policy-explicit reqwest implementation. It contains
//! **no** cost table or consumer domain type — those stay product
//! policy in the consuming host.
//!
//! - [`fake::FakeProvider`] — a deterministic, scriptable provider.
//! - [`openai::OpenAiProvider`] — a configurable OpenAI-compatible adapter over
//!   an injectable [`transport::HttpTransport`].
//! - [`anthropic::AnthropicProvider`] — a configurable Anthropic Messages API
//!   adapter over the same transport, with multimodal (image) user content.
//! - [`gemini::GeminiInteractionsProvider`] — Google's native stateless
//!   Interactions API with exact signed-thought replay.
//! - [`responses::ResponsesProvider`] — a native stateless OpenAI Responses
//!   protocol adapter, first fixture-verified against xAI's Grok deployment.
//! - [`ratelimit`] — normalization of the provider rate-limit header families
//!   into one snapshot, and the transient-throttle/spent-window split.
//! - `reqwest_transport` — opt-in streaming HTTP with explicit destination
//!   policy, origin pinning, DNS checks, and bounded redaction-safe responses.
//! - [`retry`] — retryability classification and backoff used by the agent loop
//!   to record every provider attempt.
//! - [`catalog`] — optional remote model-catalog sources. Resolution reads a
//!   host-owned cache and never the network; refresh is control-plane work.
//! - [`command`] — an opt-in, process-bounded provider mechanism for trusted,
//!   consumer-owned model CLI protocol adapters. Runtime still owns the agent
//!   loop, tools, retries, and canonical history.
#![forbid(unsafe_code)]

pub mod anthropic;
mod audio;
pub mod catalog;
pub mod citation;
#[cfg(feature = "command-provider")]
pub mod command;
pub mod discovery;
mod error_redaction;
pub mod fake;
pub mod gemini;
mod hosted;
pub mod openai;
pub mod ratelimit;
#[cfg(feature = "reqwest-transport")]
pub mod reqwest_transport;
#[cfg(feature = "reqwest-transport")]
pub use reqwest_transport::{DestinationPolicy, ReqwestTransport};
pub mod responses;
pub mod retry;
pub mod sse;
mod tool_names;
pub mod transport;
pub mod vendors;

#[cfg(test)]
mod reasoning_history_tests;

pub use agent_runtime_core as core;
pub use agent_runtime_core::provider_credential::{
    CredentialInvalidation, ProviderAuthRejection, ProviderCredentialError,
    ProviderCredentialLease, ProviderCredentialRecovery, ProviderCredentialRevision,
    ProviderCredentialSource, ProviderCredentialTarget, StaticProviderCredentialSource,
};
