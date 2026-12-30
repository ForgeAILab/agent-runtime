//! Optional asynchronous semantic history summaries.
//!
//! Commit notes at closed exchanges. Planning projects only protected state.

use agent_runtime_context::sizing::{CharRatioSizer, RequestSizer};
use agent_runtime_core::ids::SessionId;
use agent_runtime_core::usage::{SummaryReason, SummaryReport};
use serde::{Deserialize, Serialize};
use std::time::Duration;
mod selection;
use selection::*;
use std::fmt;
use std::sync::Arc;

use agent_runtime_context::compaction::SummaryProvenance;
use agent_runtime_context::{
    CacheClass, ContextFragment, ContextLane, ContextPosition, FragmentContent, FragmentId,
    FragmentKind, FragmentSource, Sensitivity,
};
use agent_runtime_core::artifact::{
    ArtifactProvenance, ArtifactRetention, ArtifactSensitivity, ArtifactStore, ArtifactWrite,
};
use agent_runtime_core::content::{ContentPart, Message, Role};
use agent_runtime_core::error::RuntimeError;
use agent_runtime_core::event::TurnFinish;
use agent_runtime_core::provider::ProviderAttemptPurpose;
use agent_runtime_core::store::{SessionStateSensitivity, VersionedSessionState};
use agent_runtime_core::usage::{Provenance, UsageDelta, UsageRecord, UsageSource};
use agent_runtime_registry::{Fingerprint, RegistryRevision};
use async_trait::async_trait;

use super::pipeline::{
    ComponentDescriptor, HarnessEvent, HistoryProjection, HistoryProjector, HistoryView,
    IdleCompactionResult, SessionStatePatch, TurnCommitHook, TurnCommitPatch, TurnCommitView,
};

use super::semantic_summary_state::SemanticSummaryState;

/// Protected state wire version.
pub const SEMANTIC_SUMMARY_STATE_SCHEMA_VERSION: u32 = 1;
/// Stable harness component identity and state namespace.
pub const SEMANTIC_SUMMARY_COMPONENT_ID: &str = "harness.semantic_summary";
/// Stable separately attributed purpose.
pub const SEMANTIC_SUMMARY_PURPOSE: &str = "context.semantic_summary";
/// Stable purpose for an explicit idle-boundary semantic compaction attempt.
pub const SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE: &str = "cache_idle_compaction";
/// Default budget for earlier user instructions.
pub const DEFAULT_SUMMARY_USER_TOKENS: u64 = 20_000;
/// Default share of the input budget that triggers summarization.
pub const DEFAULT_SUMMARY_TRIGGER_PERCENT: u8 = 85;
/// Default maximum summary length.
pub const DEFAULT_MAX_SUMMARY_CHARS: usize = 8_000;

/// Exact, idempotent input to a host-selected dedicated summary model.
#[derive(Clone)]
pub struct SummaryModelRequest {
    /// Incremental source: previous notes (never attachments) and newly omitted messages.
    pub messages: Arc<[Message]>,
    /// Exact canonical messages omitted by this projection, including earlier cuts.
    pub omitted: Arc<[Message]>,
    /// Exact canonical messages retained by this projection.
    pub kept: Arc<[Message]>,
    /// Triggering boundary.
    pub reason: SummaryReason,
    /// Stable purpose used for routing/accounting.
    pub purpose: String,
    /// Stable idempotency key for provider-side deduplication.
    pub idempotency_key: String,
    /// Maximum accepted output length.
    pub max_output_chars: usize,
}

impl fmt::Debug for SummaryModelRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SummaryModelRequest")
            .field("message_count", &self.messages.len())
            .field("purpose", &self.purpose)
            .field("idempotency_key", &self.idempotency_key)
            .field("max_output_chars", &self.max_output_chars)
            .finish()
    }
}

/// Host-provided fresh context, renewed on each summary.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SummaryAttachment {
    /// Nonempty display label.
    pub label: String,
    /// Protected content.
    pub text: String,
}

impl fmt::Debug for SummaryAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SummaryAttachment([redacted])")
    }
}

/// Dedicated summary response.
#[derive(Clone)]
pub struct SummaryModelResponse {
    /// Semantic summary text.
    pub text: String,
    /// Fresh labelled texts, rendered directly after the notes.
    pub attachments: Vec<SummaryAttachment>,
    /// Separately reported disjoint usage.
    pub usage: UsageDelta,
}

impl fmt::Debug for SummaryModelResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SummaryModelResponse")
            .field("text_chars", &self.text.chars().count())
            .field("usage_tokens", &self.usage.total())
            .finish()
    }
}

/// Host-selected model adapter used only for semantic summaries.
#[async_trait]
pub trait SummaryModel: Send + Sync + fmt::Debug {
    /// Stable model/profile id.
    fn id(&self) -> &str;

    /// Exact model/prompt adapter revision.
    fn revision(&self) -> RegistryRevision;

    /// Deadline for the attempt, including original-store I/O.
    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    /// Produces one idempotently keyed summary.
    async fn summarize(
        &self,
        request: &SummaryModelRequest,
    ) -> Result<SummaryModelResponse, RuntimeError>;
}

/// A protected summary body returned to the host that owns the session.
///
/// The body is intentionally not included in [`Debug`] output.  Hosts may
/// read it at the protected boundary with [`Self::as_str`], while redacted
/// diagnostics can retain the surrounding metadata without leaking semantic
/// content.
#[derive(Clone, PartialEq, Eq)]
pub struct ProtectedSummaryBody(String);

impl ProtectedSummaryBody {
    /// Returns the protected summary text to an authorized live caller.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProtectedSummaryBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProtectedSummaryBody([redacted])")
    }
}

/// Redaction-safe metadata and protected body for one committed summary.
#[derive(Clone, PartialEq, Eq)]
pub struct ProtectedSemanticSummary {
    /// Absolute suffix start. Coverage is this index minus `retained_users.len()`.
    pub omit_prefix: usize,
    /// Fingerprint of the exact canonical source prefix.
    pub source_fingerprint: Fingerprint,
    /// Supplemental original copy, if storage succeeded. Images use placeholders.
    pub source_artifact: Option<agent_runtime_core::artifact::ArtifactRef>,
    /// Canonical source owner even when original storage was unavailable.
    pub source_session: SessionId,
    /// User indices before the cut still projected verbatim.
    pub retained_users: Vec<usize>,
    /// Protected fresh texts.
    pub attachments: Vec<SummaryAttachment>,
    /// Revision of the generated summary body.
    pub summary_revision: RegistryRevision,
    /// Policy in effect when the notes were written.
    pub policy_revision: RegistryRevision,
    /// Dedicated summary model identity.
    pub model_id: String,
    /// Dedicated summary model/adapter revision.
    pub model_revision: RegistryRevision,
    /// Stable routing/accounting purpose.
    pub purpose: String,
    /// Content sensitivity selected by policy.
    pub sensitivity: Sensitivity,
    /// Disjoint usage attributed to the committed semantic-summary attempt.
    ///
    /// This contains accounting metadata only; it never contains summary
    /// content or source history.
    pub usage: UsageDelta,
    /// Protected semantic body.
    pub body: ProtectedSummaryBody,
}

impl ProtectedSemanticSummary {
    fn from_state(state: SemanticSummaryState, usage: UsageDelta) -> Self {
        Self {
            omit_prefix: state.omit_prefix,
            source_fingerprint: state.source_fingerprint,
            source_session: state.canonical_session.unwrap_or_else(|| {
                state
                    .source_artifact
                    .as_ref()
                    .unwrap()
                    .provenance
                    .session
                    .clone()
            }),
            source_artifact: state.source_artifact,
            retained_users: state.retained_users,
            attachments: state.attachments,
            summary_revision: state.summary_revision,
            policy_revision: state.policy_revision,
            model_id: state.model_id,
            model_revision: state.model_revision,
            purpose: state.purpose,
            sensitivity: state.sensitivity,
            usage,
            body: ProtectedSummaryBody(state.summary),
        }
    }
}

/// Decodes and validates one protected semantic-summary extension value.
///
/// This is the narrow host recovery seam for stores that keep Sensitive
/// extension state outside their ordinary session JSON. The returned body is
/// protected in [`ProtectedSummaryBody`] and must not cross an observability
/// or redaction-safe persistence boundary. Before installing the state,
/// callers must also validate the idle session boundary, source session, and
/// canonical history prefix. The writer and policy are provenance only.
pub fn protected_semantic_summary_from_state(
    persisted: &VersionedSessionState,
    usage: UsageDelta,
) -> Result<ProtectedSemanticSummary, RuntimeError> {
    Ok(ProtectedSemanticSummary::from_state(
        decode(persisted)?,
        usage,
    ))
}

impl fmt::Debug for ProtectedSemanticSummary {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProtectedSemanticSummary")
            .field("omit_prefix", &self.omit_prefix)
            .field("source_fingerprint", &self.source_fingerprint)
            .field("source_artifact", &self.source_artifact)
            .field("summary_revision", &self.summary_revision)
            .field("policy_revision", &self.policy_revision)
            .field("model_id", &self.model_id)
            .field("model_revision", &self.model_revision)
            .field("purpose", &self.purpose)
            .field("sensitivity", &self.sensitivity)
            .field("usage", &self.usage)
            .field("body", &self.body)
            .finish()
    }
}

/// Host policy for semantic summarization.
#[derive(Debug, Clone)]
pub struct SemanticSummaryPolicy {
    /// Policy revision.
    pub revision: RegistryRevision,
    /// Share of the input budget at which summarization fires,
    /// as a percentage.
    pub trigger_percent: u8,
    /// Resolved input budget the trigger share applies to.
    ///
    /// The host supplies this from its resolved model limits; the coordinator
    /// has no way to discover it. A zero budget is rejected rather than
    /// silently disabling summarization.
    pub input_budget_tokens: u64,
    /// Tokens available for earlier users, most recent first.
    pub retain_user_tokens: u64,
    /// Override for recent exchanges (default: max(20k, input / 10)).
    pub retain_exchange_tokens: Option<u64>,
    /// Combined notes and attachments ceiling as a percentage of input.
    pub max_summary_percent: u8,
    /// Maximum aggregate character count of attachment labels and texts.
    pub max_attachment_chars: usize,
    /// Maximum number of attachments.
    pub max_attachments: usize,
    /// Maximum accepted summary length.
    pub max_summary_chars: usize,
    /// Maximum separately attributed model usage.
    pub max_usage_tokens: u64,
    /// Summary/original content handling.
    pub sensitivity: Sensitivity,
    /// Original-artifact retention.
    pub retention: ArtifactRetention,
}

impl SemanticSummaryPolicy {
    /// Creates a conservative policy.
    pub fn new(revision: RegistryRevision) -> Self {
        Self {
            revision,
            trigger_percent: DEFAULT_SUMMARY_TRIGGER_PERCENT,
            input_budget_tokens: 0,
            retain_user_tokens: DEFAULT_SUMMARY_USER_TOKENS,
            retain_exchange_tokens: None,
            max_summary_percent: 15,
            max_attachment_chars: 40_000,
            max_attachments: 8,
            max_summary_chars: DEFAULT_MAX_SUMMARY_CHARS,
            // A single source window may already be hundreds of thousands of tokens.
            max_usage_tokens: 1_000_000,
            sensitivity: Sensitivity::Sensitive,
            retention: ArtifactRetention::Session,
        }
    }

    /// Validates policy invariants.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if !(1..=100).contains(&self.max_summary_percent)
            || self.max_summary_chars < 256
            || self.max_usage_tokens == 0
        {
            return Err(RuntimeError::config(
                "invalid semantic summary output or usage bounds",
            ));
        }
        // A zero budget would make every pressure comparison vacuous, which
        // reads as "summarization configured" while never summarizing.
        if self.input_budget_tokens == 0 {
            return Err(RuntimeError::config(
                "semantic summary policy needs a positive input budget to measure pressure against",
            ));
        }
        if self.trigger_percent == 0 || self.trigger_percent > 100 {
            return Err(RuntimeError::config(
                "semantic summary trigger percent must be between 1 and 100",
            ));
        }
        if self.sensitivity == Sensitivity::Secret {
            return Err(RuntimeError::config(
                "secret content must never be semantically summarized",
            ));
        }
        Ok(())
    }
}

/// Standard coordinator: protected original store + dedicated model +
/// deterministic projection.
#[derive(Clone)]
pub struct SemanticSummaryCoordinator {
    store: Arc<dyn ArtifactStore>,
    model: Arc<dyn SummaryModel>,
    policy: SemanticSummaryPolicy,
}

impl fmt::Debug for SemanticSummaryCoordinator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SemanticSummaryCoordinator")
            .field("model_id", &self.model.id())
            .field("model_revision", &self.model.revision())
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl SemanticSummaryCoordinator {
    /// Creates and validates a coordinator.
    pub fn new(
        store: Arc<dyn ArtifactStore>,
        model: Arc<dyn SummaryModel>,
        policy: SemanticSummaryPolicy,
    ) -> Result<Self, RuntimeError> {
        policy.validate()?;
        if model.id().trim().is_empty() {
            return Err(RuntimeError::config(
                "semantic summary model id must not be empty",
            ));
        }
        Ok(Self {
            store,
            model,
            policy,
        })
    }

    fn descriptor_value(&self) -> ComponentDescriptor {
        ComponentDescriptor::new(
            SEMANTIC_SUMMARY_COMPONENT_ID,
            RegistryRevision::new(format!(
                "{}:{}:{}",
                self.policy.revision,
                self.model.id(),
                self.model.revision()
            )),
        )
    }

    fn valid_texts(&self, notes: &str, attachments: &[SummaryAttachment]) -> bool {
        !notes.trim().is_empty()
            && notes.chars().count() <= self.policy.max_summary_chars
            && attachments.len() <= self.policy.max_attachments
            && attachments
                .iter()
                .all(|a| !a.label.trim().is_empty() && !a.text.trim().is_empty())
            && attachments
                .iter()
                .map(|a| a.label.chars().count() + a.text.chars().count())
                .sum::<usize>()
                <= self.policy.max_attachment_chars
    }

    pub(crate) fn threshold(&self) -> u64 {
        self.policy
            .input_budget_tokens
            .saturating_mul(u64::from(self.policy.trigger_percent))
            .div_ceil(100)
    }

    fn under_context_pressure(&self, usage: &[UsageRecord], planned: Option<u64>) -> bool {
        let reported = usage
            .iter()
            .rev()
            .find(|r| r.source == UsageSource::ProviderAttempt)
            .map_or(0, |r| r.delta.input_tokens());
        planned.unwrap_or_default().max(reported) >= self.threshold()
    }

    /// The ledger and the projection cross the same checkpoint. A restart at
    /// Planning cannot replay a call, even a failed one with no extension state.
    fn next_attempt(&self, view: &TurnCommitView, before: u64) -> Option<u8> {
        let mut attempts = view.usage.iter().rev().filter_map(|record| {
            let report = record.provenance.summary.as_deref()?;
            (report.reason == SummaryReason::InsideTurn && report.turn == view.turn)
                .then_some((report, record.provenance.failed))
        });
        let Some((last, failed)) = attempts.next() else {
            return Some(1);
        };
        if last.history_len == view.history.len() {
            return None;
        }
        // A successful cut starts a new pressure cycle. Never exhaust the
        // retry budget just because several successful windows filled up.
        if !failed {
            return Some(1);
        }
        let growth = self.policy.input_budget_tokens.div_ceil(20);
        if before.saturating_sub(last.tokens_before) < growth {
            return None;
        }
        let failures = 1 + attempts.filter(|(_, failed)| *failed).take(2).count();
        (failures < 3).then_some(failures as u8 + 1)
    }

    pub(crate) async fn summarize(
        &self,
        view: &TurnCommitView,
        purpose: &str,
        reason: SummaryReason,
        active: Option<usize>,
        trigger: Option<u64>,
        sizer: &dyn RequestSizer,
    ) -> Result<TurnCommitPatch, RuntimeError> {
        if view.finish != TurnFinish::Completed {
            return Ok(TurnCommitPatch::default());
        }
        if !valid_purpose(purpose) || trigger.is_some_and(|t| t > self.threshold()) {
            return Err(RuntimeError::config(
                "invalid semantic summary purpose or trigger",
            ));
        }
        if reason == SummaryReason::InsideTurn
            && view.planned_input_tokens.unwrap_or_default() < self.threshold()
        {
            return Ok(TurnCommitPatch::default());
        }
        let existing = view.state.as_ref().map(decode).transpose()?;
        let old = existing.as_ref();
        let size = |text: String| u64::from(sizer.size_message(&Message::text(Role::System, text)));
        let old_tokens = old.map_or(0, |state| size(render(&state.summary, &state.attachments)));
        let visible = |i: usize| old.is_none_or(|state| !state.omitted(i));
        let before = view.planned_input_tokens.unwrap_or_else(|| {
            old_tokens
                + view
                    .history
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| visible(*i))
                    .map(|(_, m)| u64::from(sizer.size_message(m)))
                    .sum::<u64>()
        });
        if (reason == SummaryReason::AfterTurn
            && !self.under_context_pressure(&view.usage, Some(before)))
            || trigger.is_some_and(|t| before < t)
        {
            return Ok(TurnCommitPatch::default());
        }
        let attempt = match reason {
            SummaryReason::InsideTurn | SummaryReason::AfterTurn => {
                let Some(n) = self.next_attempt(view, before) else {
                    return Ok(TurnCommitPatch::default());
                };
                n
            }
            SummaryReason::Idle | SummaryReason::Host => 1,
        };
        let Some(mut cut) = select(&view.history, active, &self.policy, sizer) else {
            return Ok(TurnCommitPatch::default());
        };
        if let Some(state) = old {
            verify(
                &view.history,
                state.omit_prefix,
                &state.retained_users,
                &state.source_fingerprint,
            )?;
            // A larger user allowance must not resurrect messages already
            // incorporated into the notes (or block all future extensions).
            cut.users.retain(|&i| !state.omitted(i));
            if cut.prefix < state.omit_prefix
                || cut.count() <= state.omit_prefix - state.retained_users.len()
            {
                return Ok(TurnCommitPatch::default());
            }
        }
        let source_fingerprint = fingerprint(&view.history[..cut.prefix])?;
        let mut omitted = Vec::new();
        let mut kept = Vec::new();
        let mut messages = Vec::new();
        let mut replaced = old_tokens;
        if let Some(state) = old {
            messages.push(Message::assistant(vec![ContentPart::text(format!(
                "Previously committed semantic summary:\n{}",
                state.summary
            ))]));
        }
        for (i, message) in view.history.iter().enumerate() {
            if cut.omits(i) {
                omitted.push(message.clone());
                if visible(i) {
                    replaced += u64::from(sizer.size_message(message));
                    if old.is_some() {
                        messages.push(message.clone());
                    }
                }
            } else {
                kept.push(message.clone());
            }
        }
        let idempotency_key = Fingerprint::of_fields([
            purpose.as_bytes(),
            view.session.as_str().as_bytes(),
            self.descriptor_value().revision().as_str().as_bytes(),
            source_fingerprint.as_str().as_bytes(),
            fingerprint(&kept)?.as_str().as_bytes(),
            old.map_or(&[][..], |s| s.summary_revision.as_str().as_bytes()),
        ])
        .as_str()
        .to_owned();
        let sensitivity = if self.policy.sensitivity == Sensitivity::Public {
            ArtifactSensitivity::Public
        } else {
            ArtifactSensitivity::Sensitive
        };
        let write = ArtifactWrite {
            bytes: original(&omitted),
            media_type: "application/vnd.agent-runtime.history+json".into(),
            sensitivity,
            retention: self.policy.retention,
            provenance: ArtifactProvenance::new(view.session.clone(), purpose)
                .with_turn(view.turn.clone()),
            idempotency_key: idempotency_key.clone(),
        };
        let length = write.bytes.len() as u64;
        let deadline = tokio::time::Instant::now() + self.model.timeout();
        let source_artifact = tokio::time::timeout_at(deadline, self.store.put(write))
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|r| {
                r.validate().is_ok()
                    && r.provenance.session == view.session
                    && r.provenance.purpose == purpose
                    && r.byte_length == length
                    && r.sensitivity == sensitivity
            });
        let mut report = SummaryReport {
            attempt,
            model_id: self.model.id().into(),
            model_revision: self.model.revision().as_str().into(),
            policy_revision: self.policy.revision.as_str().into(),
            reason,
            turn: view.turn.clone(),
            history_len: view.history.len(),
            covered_messages: cut.count(),
            tokens_before: before,
            tokens_after: before,
            original_stored: source_artifact.is_some(),
        };
        let omitted: Arc<[Message]> = omitted.into();
        let request = SummaryModelRequest {
            messages: if old.is_none() {
                omitted.clone()
            } else {
                messages.into()
            },
            omitted,
            kept: kept.into(),
            purpose: purpose.into(),
            reason,
            idempotency_key,
            max_output_chars: self.policy.max_summary_chars,
        };
        let response = tokio::time::timeout_at(deadline, self.model.summarize(&request)).await;
        let mut usage = UsageDelta::new();
        let result = match response {
            Err(_) => Err("summary_model_timeout"),
            Ok(Err(_)) => Err("summary_model_unavailable"),
            Ok(Ok(response)) => {
                usage = response.usage;
                let summary = response.text.trim().to_owned();
                if usage.total() > self.policy.max_usage_tokens {
                    Err("summary_usage_limit_exceeded")
                } else if !self.valid_texts(&summary, &response.attachments) {
                    Err("summary_output_invalid")
                } else {
                    let cost = size(render(&summary, &response.attachments));
                    if cost.saturating_mul(100)
                        > self
                            .policy
                            .input_budget_tokens
                            .saturating_mul(u64::from(self.policy.max_summary_percent))
                    {
                        Err("summary_output_budget_exceeded")
                    } else {
                        report.tokens_after = before.saturating_sub(replaced).saturating_add(cost);
                        Ok((summary, response.attachments))
                    }
                }
            }
        };
        let record = UsageRecord {
            source: UsageSource::SemanticSummary,
            provenance: Provenance {
                purpose: Some(purpose.into()),
                attempt_purpose: (reason == SummaryReason::Idle)
                    .then_some(ProviderAttemptPurpose::IdleCompaction),
                summary: Some(Box::new(report)),
                failed: result.is_err(),
                ..Provenance::default()
            },
            delta: usage,
        };
        let mut patch = TurnCommitPatch {
            usage: vec![record],
            ..TurnCommitPatch::default()
        };
        match result {
            Err(failure) => patch.events.push(HarnessEvent::SemanticSummaryFallback {
                reason: if reason == SummaryReason::InsideTurn || attempt > 1 {
                    format!("{failure} (try {attempt}/3)")
                } else {
                    failure.into()
                },
            }),
            Ok((summary, attachments)) => {
                let mut state = SemanticSummaryState {
                    schema_version: SEMANTIC_SUMMARY_STATE_SCHEMA_VERSION,
                    policy_revision: self.policy.revision.clone(),
                    omit_prefix: cut.prefix,
                    retained_users: cut.users,
                    canonical_session: source_artifact.is_none().then(|| view.session.clone()),
                    source_artifact,
                    source_fingerprint,
                    summary,
                    attachments,
                    summary_revision: RegistryRevision::new("pending"),
                    model_id: self.model.id().into(),
                    model_revision: self.model.revision(),
                    purpose: purpose.into(),
                    sensitivity: self.policy.sensitivity,
                };
                state.summary_revision = state.revision();
                let value = serde_json::to_value(&state)
                    .map_err(|_| RuntimeError::internal("cannot encode semantic summary state"))?;
                patch.state = Some(SessionStatePatch::sensitive(
                    self.descriptor_value().revision().clone(),
                    value,
                ));
            }
        }
        Ok(patch)
    }
}

#[async_trait]
impl TurnCommitHook for SemanticSummaryCoordinator {
    fn descriptor(&self) -> ComponentDescriptor {
        self.descriptor_value()
    }
    fn flat_summary(&self) -> Option<&Self> {
        Some(self)
    }
    async fn after_commit(&self, view: &TurnCommitView) -> Result<TurnCommitPatch, RuntimeError> {
        self.summarize(
            view,
            SEMANTIC_SUMMARY_PURPOSE,
            SummaryReason::AfterTurn,
            None,
            None,
            &CharRatioSizer::new(),
        )
        .await
    }
    async fn after_idle_compaction(
        &self,
        view: &TurnCommitView,
    ) -> Result<IdleCompactionResult, RuntimeError> {
        Ok(IdleCompactionResult::complete(
            self.summarize(
                view,
                SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE,
                SummaryReason::Idle,
                None,
                None,
                &CharRatioSizer::new(),
            )
            .await?,
        ))
    }
}

pub(crate) fn protected_summary_from_patch(
    patch: &TurnCommitPatch,
) -> Result<Option<ProtectedSemanticSummary>, RuntimeError> {
    let Some(state) = &patch.state else {
        return Ok(None);
    };
    let mut usage = UsageDelta::new();
    for record in &patch.usage {
        usage.merge(&record.delta);
    }
    protected_semantic_summary_from_state(&state.clone().into_state(), usage).map(Some)
}

impl ProtectedSemanticSummary {
    pub(crate) fn verify_history(&self, history: &[Message]) -> Result<(), RuntimeError> {
        verify(
            history,
            self.omit_prefix,
            &self.retained_users,
            &self.source_fingerprint,
        )
    }
}

#[async_trait]
impl HistoryProjector for SemanticSummaryCoordinator {
    fn descriptor(&self) -> ComponentDescriptor {
        self.descriptor_value()
    }
    async fn project(&self, view: &HistoryView) -> Result<HistoryProjection, RuntimeError> {
        self.project_history(view, None)
    }
}

impl SemanticSummaryCoordinator {
    pub(crate) fn project_history(
        &self,
        view: &HistoryView,
        generations: Option<&std::sync::Mutex<crate::runtime::history::HistoryGenerations>>,
    ) -> Result<HistoryProjection, RuntimeError> {
        let Some(persisted) = &view.state else {
            return Ok(HistoryProjection::default());
        };
        let state = decode(persisted)?;
        // Retained positions and wire integrity must still be validated on a
        // cache hit: they can change independently of the canonical prefix.
        let prefix = state.omit_prefix;
        let expected = &state.source_fingerprint;
        verify_users(&view.history, prefix, &state.retained_users)?;
        let check = || verify_prefix(&view.history, prefix, expected);
        if let Some(generations) = generations {
            generations
                .lock()
                .expect("history generations poisoned")
                .verify_summary(&view.history, prefix, expected, check)?;
        } else {
            check()?;
        }
        let summary_id = FragmentId::new(format!(
            "semantic-summary:{}",
            state.source_fingerprint.as_str()
        ));
        let summary = ContextFragment::new(
            summary_id.as_str(),
            FragmentKind::Summary,
            FragmentSource::Compactor,
            state.summary_revision.clone(),
            FragmentContent::Text(render(&state.summary, &state.attachments)),
        )
        .with_position(ContextPosition::new(ContextLane::Memory, 1))
        .with_cache_class(CacheClass::Stable)
        .with_sensitivity(state.sensitivity);
        let covers = (0..state.omit_prefix)
            .filter(|&i| state.omitted(i))
            .map(|i| FragmentId::new(format!("history:{i}")))
            .collect();
        Ok(HistoryProjection {
            omit_prefix: state.omit_prefix,
            retained_users: state.retained_users,
            summaries: vec![summary],
            provenance: vec![SummaryProvenance {
                lossless: None,
                summary: summary_id,
                covers,
                policy_revision: state.policy_revision,
                source_artifact: state.source_artifact,
                model_purpose: Some(state.purpose),
                model_revision: Some(state.model_revision),
                sensitivity: Some(state.sensitivity),
            }],
        })
    }
}

/// Full-history forks inherit notes, not access to the parent's artifact.
pub(crate) fn fork_summary(
    persisted: &VersionedSessionState,
    child: &SessionId,
) -> Result<VersionedSessionState, RuntimeError> {
    let mut state = decode(persisted)?;
    state.source_artifact = None;
    state.canonical_session = Some(child.clone());
    state.summary_revision = state.revision();
    Ok(VersionedSessionState {
        value: serde_json::to_value(state)
            .map_err(|_| RuntimeError::internal("cannot encode fork summary"))?,
        ..persisted.clone()
    })
}

#[cfg(test)]
mod tests;
