//! Structural compaction: the policy-driven [`Compactor`] implementation that
//! keeps a plan under budget without ever losing required content or
//! breaking a tool-call/result pairing.
//!
//! The planner leaves fitting requests alone. On a recoverable input-budget
//! overflow, [`StructuralCompactor`] strips prior unsigned reasoning, evicts
//! optional non-conversation context and bounds tool results toward the low
//! watermark. Only if the request still exceeds the hard budget does it
//! shorten messages or drop turns, stopping as soon as the request fits.
//! The high watermark applies only to direct calls to
//! [`StructuralCompactor::maybe_compact`].
//! Required fragments and tool pairings are checked by [`validate_compacted`].
//!
//! This deterministic package never fabricates semantic summaries. A
//! harness-level coordinator may submit an explicit [`FragmentKind::Summary`]
//! together with [`SummaryProvenance`]; [`validate_compacted`] rejects any
//! outcome that claims a `Sensitivity::Secret` source. The planner rejects
//! any candidate that still exceeds the hard budget.
//!
//! The runtime is responsible for folding [`CompactionPolicy::revision`] into
//! a plan's [`crate::plan::PlanInputs`] under the key `"compaction_policy"`;
//! [`crate::planner::ContextPlanner`] never populates that seam itself (see
//! `plan.rs`).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use agent_runtime_core::artifact::ArtifactRef;
use agent_runtime_core::content::{ContentPart, Message, Role};
use agent_runtime_core::ids::ToolCallId;
use agent_runtime_registry::{Fingerprint, RegistryRevision, TrustClass};

use crate::budget::{BudgetReport, ContextBudget};
use crate::fragment::{
    ContextFragment, ContextLane, ConversationGroupId, FragmentContent, FragmentId, FragmentKind,
    Requirement, Sensitivity,
};
use crate::planner::{Compactor, validate_pairing};
use crate::sizing::{DEFAULT_CHARS_PER_TOKEN, RequestSizer};

/// Maximum characters accepted for opaque lossless-summary identities.
pub const MAX_LOSSLESS_ID_CHARS: usize = 256;
/// Maximum characters accepted for lossless producer labels and revisions.
pub const MAX_LOSSLESS_METADATA_CHARS: usize = 256;
/// Maximum direct child identities retained in one lossless provenance record.
pub const MAX_LOSSLESS_CHILD_IDS: usize = 256;
/// Maximum guard/transformation revisions retained in one joined
/// classification.
pub const MAX_LOSSLESS_CLASSIFICATION_REVISIONS: usize = 256;

/// The joined security/provenance classification of a lossless summary.
///
/// The context crate carries only redaction-safe classification metadata here:
/// no source or summary body is retained. Guard and transformation revisions
/// are strings because the neutral guard contract intentionally does not make
/// its revision wrapper serializable; the values still participate in
/// fingerprints and replay dependencies at the manifest boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LosslessSummaryClassification {
    /// Most-sensitive source classification covered by the summary.
    pub sensitivity: Sensitivity,
    /// Least-trusted source classification covered by the summary.
    pub trust: TrustClass,
    /// The canonical guard revision selected for the joined source, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_revision: Option<String>,
    /// Every guard revision contributing to the joined source.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub guard_revisions: BTreeSet<String>,
    /// The canonical transformation revision selected for the joined source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transformation_revision: Option<RegistryRevision>,
    /// Every transformation revision contributing to the joined source.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub transformation_revisions: BTreeSet<String>,
}

impl LosslessSummaryClassification {
    /// Creates a classification without guard or transformation metadata.
    pub fn new(sensitivity: Sensitivity, trust: TrustClass) -> Self {
        Self {
            sensitivity,
            trust,
            guard_revision: None,
            guard_revisions: BTreeSet::new(),
            transformation_revision: None,
            transformation_revisions: BTreeSet::new(),
        }
    }

    /// Records a canonical guard revision.
    pub fn with_guard_revision(mut self, revision: impl Into<String>) -> Self {
        let revision = revision.into();
        self.guard_revisions.insert(revision.clone());
        self.guard_revision = Some(revision);
        self
    }

    /// Records every guard revision contributing to the joined source.
    pub fn with_guard_revisions(
        mut self,
        revisions: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        for revision in revisions {
            self.guard_revisions.insert(revision.into());
        }
        self.guard_revision = (self.guard_revisions.len() == 1)
            .then(|| self.guard_revisions.iter().next().cloned())
            .flatten();
        self
    }

    /// Records a canonical transformation revision.
    pub fn with_transformation_revision(mut self, revision: RegistryRevision) -> Self {
        self.transformation_revisions
            .insert(revision.as_str().to_owned());
        self.transformation_revision = Some(revision);
        self
    }

    /// Records every transformation revision contributing to the joined
    /// source.
    pub fn with_transformation_revisions(
        mut self,
        revisions: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        for revision in revisions {
            self.transformation_revisions.insert(revision.into());
        }
        self.transformation_revision = (self.transformation_revisions.len() == 1)
            .then(|| {
                self.transformation_revisions
                    .iter()
                    .next()
                    .cloned()
                    .map(RegistryRevision::new)
            })
            .flatten();
        self
    }
}

/// How a lossless summary was produced.
///
/// Deterministic summaries identify their algorithm and intentionally carry no
/// model requirement. Model summaries carry the model identity, revision, and
/// purpose needed for equivalent replay and protected-state validation.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "producer", rename_all = "snake_case")]
pub enum LosslessSummaryProducer {
    /// Produced without provider/model I/O by a deterministic algorithm.
    Deterministic {
        /// Revision of the deterministic reduction algorithm.
        algorithm_revision: RegistryRevision,
    },
    /// Produced by a summary model.
    Model {
        /// Opaque model identity.
        model_id: String,
        /// Model revision used for the response.
        model_revision: RegistryRevision,
        /// Dedicated purpose bound to the model call.
        purpose: String,
        /// Numeric escalation level selected for the model attempt (1..=3).
        escalation_level: u8,
    },
}

impl fmt::Debug for LosslessSummaryProducer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deterministic { algorithm_revision } => formatter
                .debug_struct("LosslessSummaryProducer::Deterministic")
                .field("algorithm_revision", algorithm_revision)
                .finish(),
            Self::Model {
                model_id,
                model_revision,
                purpose,
                escalation_level,
            } => formatter
                .debug_struct("LosslessSummaryProducer::Model")
                .field("model_id", &Fingerprint::of(model_id.as_bytes()))
                .field("model_revision", model_revision)
                .field("purpose", &Fingerprint::of(purpose.as_bytes()))
                .field("escalation_level", escalation_level)
                .finish(),
        }
    }
}

/// Redaction-safe provenance for a summary node projected into context.
///
/// This is deliberately independent of `agent-runtime-lcm`: the context
/// planner can accept a host's neutral lossless metadata without depending on
/// a storage implementation or importing LCM identity types. The exact
/// covered fragment ids remain on [`SummaryProvenance::covers`]; this record
/// carries the durable timeline/node metadata needed by manifests and replay.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LosslessSummaryProvenance {
    /// Opaque logical timeline identity.
    pub timeline_id: String,
    /// Opaque summary-node identity.
    pub node_id: String,
    /// DAG revision at which this node was observed.
    pub dag_revision: u64,
    /// Revision assigned to the node by its successful commit.
    pub node_revision: u64,
    /// Host authorization/configuration revision binding the timeline.
    pub authorization_revision: RegistryRevision,
    /// Adapter/schema semantic revision of the backing lossless store.
    pub store_revision: RegistryRevision,
    /// Store-view authorization revision used for this projection.
    pub store_view_revision: RegistryRevision,
    /// Inclusive source-range start.
    pub source_range_start: u64,
    /// Inclusive source-range end.
    pub source_range_end: u64,
    /// Number of covered source positions.
    pub covered_count: u64,
    /// Number of source tokens before summarization.
    pub source_tokens: u64,
    /// Number of tokens in the projected summary.
    pub token_count: u64,
    /// Fingerprint of the covered immutable source.
    pub source_fingerprint: Fingerprint,
    /// LCM summary policy revision.
    pub policy_revision: RegistryRevision,
    /// LCM deterministic algorithm revision.
    pub algorithm_revision: RegistryRevision,
    /// Request-sizer revision used for strict shrink validation.
    pub sizer_revision: RegistryRevision,
    /// Revision of the protected summary body/content.
    pub summary_revision: RegistryRevision,
    /// Joined source classification.
    pub classification: LosslessSummaryClassification,
    /// Summary producer and its replay-relevant identity.
    pub producer: LosslessSummaryProducer,
    /// Bounded direct child identities for a condensed node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_node_ids: Vec<String>,
    /// Idempotency operation identity, when this projection carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// Idempotency operation fingerprint, when this projection carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_fingerprint: Option<Fingerprint>,
}

impl fmt::Debug for LosslessSummaryProvenance {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LosslessSummaryProvenance")
            .field("timeline_id", &Fingerprint::of(self.timeline_id.as_bytes()))
            .field("node_id", &Fingerprint::of(self.node_id.as_bytes()))
            .field("dag_revision", &self.dag_revision)
            .field("node_revision", &self.node_revision)
            .field("authorization_revision", &self.authorization_revision)
            .field("store_revision", &self.store_revision)
            .field("store_view_revision", &self.store_view_revision)
            .field("source_range_start", &self.source_range_start)
            .field("source_range_end", &self.source_range_end)
            .field("covered_count", &self.covered_count)
            .field("source_tokens", &self.source_tokens)
            .field("token_count", &self.token_count)
            .field("source_fingerprint", &self.source_fingerprint)
            .field("policy_revision", &self.policy_revision)
            .field("algorithm_revision", &self.algorithm_revision)
            .field("sizer_revision", &self.sizer_revision)
            .field("summary_revision", &self.summary_revision)
            .field("classification", &self.classification)
            .field("producer", &self.producer)
            .field(
                "child_node_ids",
                &self
                    .child_node_ids
                    .iter()
                    .map(|id| Fingerprint::of(id.as_bytes()))
                    .collect::<Vec<_>>(),
            )
            .field(
                "operation_id",
                &self
                    .operation_id
                    .as_ref()
                    .map(|id| Fingerprint::of(id.as_bytes())),
            )
            .field("operation_fingerprint", &self.operation_fingerprint)
            .finish()
    }
}

impl LosslessSummaryProvenance {
    /// Returns whether this record has a valid non-empty source range.
    pub fn has_valid_range(&self) -> bool {
        self.source_range_start <= self.source_range_end
            && self.covered_count > 0
            && self
                .source_range_end
                .checked_sub(self.source_range_start)
                .and_then(|length| length.checked_add(1))
                == Some(self.covered_count)
    }

    /// Returns whether this record is safe to use as semantic projection
    /// provenance. This checks metadata shape and producer requirements only;
    /// coverage against a particular history is the driver's responsibility.
    pub fn validate(&self) -> Result<(), SummaryProvenanceError> {
        if !bounded_identity(&self.timeline_id)
            || !bounded_identity(&self.node_id)
            || !bounded_revision(&self.authorization_revision)
            || !bounded_revision(&self.store_revision)
            || !bounded_revision(&self.store_view_revision)
            || !bounded_revision(&self.policy_revision)
            || !bounded_revision(&self.algorithm_revision)
            || !bounded_revision(&self.sizer_revision)
            || !bounded_revision(&self.summary_revision)
        {
            return Err(SummaryProvenanceError::MissingIdentity);
        }
        if !self.has_valid_range()
            || self.node_revision == 0
            || self.node_revision > self.dag_revision
            || self.source_tokens == 0
            || self.token_count == 0
            || self.token_count >= self.source_tokens
            || self.child_node_ids.len() > MAX_LOSSLESS_CHILD_IDS
            || self.child_node_ids.iter().any(|id| !bounded_identity(id))
            || self.child_node_ids.iter().collect::<BTreeSet<_>>().len()
                != self.child_node_ids.len()
            || self
                .operation_id
                .as_deref()
                .is_some_and(|id| !bounded_identity(id))
            || self.operation_id.is_some() != self.operation_fingerprint.is_some()
            || !valid_classification(&self.classification)
        {
            return Err(SummaryProvenanceError::InvalidRange);
        }
        if self.classification.sensitivity == Sensitivity::Secret {
            return Err(SummaryProvenanceError::SecretSource);
        }
        match &self.producer {
            LosslessSummaryProducer::Deterministic { algorithm_revision } => {
                if !bounded_revision(algorithm_revision)
                    || self.algorithm_revision != *algorithm_revision
                {
                    return Err(SummaryProvenanceError::RevisionMismatch);
                }
            }
            LosslessSummaryProducer::Model {
                model_id,
                model_revision,
                purpose,
                escalation_level,
            } if !bounded_identity(model_id)
                || !bounded_revision(model_revision)
                || !bounded_metadata(purpose)
                || !(1..=3).contains(escalation_level) =>
            {
                return Err(SummaryProvenanceError::MissingModelMetadata);
            }
            LosslessSummaryProducer::Model { .. } => {}
        }
        Ok(())
    }
}

fn bounded_identity(value: &str) -> bool {
    !value.trim().is_empty() && value.chars().count() <= MAX_LOSSLESS_ID_CHARS
}

fn bounded_metadata(value: &str) -> bool {
    !value.trim().is_empty() && value.chars().count() <= MAX_LOSSLESS_METADATA_CHARS
}

fn bounded_revision(revision: &RegistryRevision) -> bool {
    bounded_metadata(revision.as_str())
}

fn valid_classification(classification: &LosslessSummaryClassification) -> bool {
    classification.guard_revisions.len() <= MAX_LOSSLESS_CLASSIFICATION_REVISIONS
        && classification.transformation_revisions.len() <= MAX_LOSSLESS_CLASSIFICATION_REVISIONS
        && classification
            .guard_revision
            .as_deref()
            .is_none_or(bounded_metadata)
        && match (
            classification.guard_revision.as_ref(),
            classification.guard_revisions.len(),
        ) {
            (None, 0) | (None, 2..=usize::MAX) => true,
            (Some(revision), 1) => classification.guard_revisions.contains(revision),
            _ => false,
        }
        && classification
            .guard_revisions
            .iter()
            .all(|revision| bounded_metadata(revision))
        && classification
            .transformation_revision
            .as_ref()
            .is_none_or(bounded_revision)
        && match (
            classification.transformation_revision.as_ref(),
            classification.transformation_revisions.len(),
        ) {
            (None, 0) | (None, 2..=usize::MAX) => true,
            (Some(revision), 1) => classification
                .transformation_revisions
                .contains(revision.as_str()),
            _ => false,
        }
        && classification
            .transformation_revisions
            .iter()
            .all(|revision| bounded_metadata(revision))
}

/// Why summary provenance cannot be accepted for semantic projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryProvenanceError {
    /// The summary lacks the exact artifact or lossless identity needed to
    /// recover its source.
    MissingIdentity,
    /// The source range/count metadata is inconsistent.
    InvalidRange,
    /// Secret content was marked as summary input.
    SecretSource,
    /// A model-produced summary omitted required model metadata.
    MissingModelMetadata,
    /// The deterministic producer and record algorithm revisions disagree.
    RevisionMismatch,
    /// The outer summary classification disagrees with its lossless record.
    ClassificationMismatch,
    /// The exact covered fragment list disagrees with the lossless range.
    CoverageMismatch,
    /// A legacy artifact-backed summary omitted its model metadata.
    MissingLegacyMetadata,
    /// Legacy and lossless provenance were mixed in one record.
    MixedProvenance,
}

impl fmt::Display for SummaryProvenanceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::MissingIdentity => "summary provenance identity is missing",
            Self::InvalidRange => "summary provenance range is invalid",
            Self::SecretSource => "secret source cannot be summarized",
            Self::MissingModelMetadata => "model summary provenance is missing model metadata",
            Self::RevisionMismatch => "summary producer revision does not match its record",
            Self::ClassificationMismatch => {
                "summary classification does not match its lossless record"
            }
            Self::CoverageMismatch => "summary coverage does not match its lossless range",
            Self::MissingLegacyMetadata => {
                "legacy artifact-backed summary provenance is incomplete"
            }
            Self::MixedProvenance => "legacy and lossless summary provenance were mixed",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for SummaryProvenanceError {}

/// Which original fragment ids one summary replaced, and under which policy
/// revision — the provenance the "summaries carry provenance" requirement
/// demands. Lives beside the fragment rather than on it, since
/// [`ContextFragment`] has no compaction-specific fields.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryProvenance {
    /// The summary fragment's id.
    pub summary: FragmentId,
    /// The ids of the fragments this summary replaces, sorted for
    /// determinism.
    pub covers: Vec<FragmentId>,
    /// The compaction policy revision in effect when the summary was made.
    pub policy_revision: RegistryRevision,
    /// Protected artifact containing the exact originals, for recoverable
    /// semantic summaries. Structural-only outcomes leave this absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_artifact: Option<ArtifactRef>,
    /// Dedicated model-purpose label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_purpose: Option<String>,
    /// Model/implementation revision that produced the semantic summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_revision: Option<RegistryRevision>,
    /// Maximum sensitivity among covered originals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<Sensitivity>,
    /// Neutral lossless-summary metadata, when this summary came from an LCM
    /// timeline/DAG rather than a protected legacy artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lossless: Option<LosslessSummaryProvenance>,
}

impl fmt::Debug for SummaryProvenance {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SummaryProvenance")
            .field(
                "summary",
                &Fingerprint::of(self.summary.as_str().as_bytes()),
            )
            .field(
                "covers",
                &self
                    .covers
                    .iter()
                    .map(|id| Fingerprint::of(id.as_str().as_bytes()))
                    .collect::<Vec<_>>(),
            )
            .field("policy_revision", &self.policy_revision)
            .field(
                "source_artifact",
                &self
                    .source_artifact
                    .as_ref()
                    .map(|artifact| Fingerprint::of(artifact.id.as_str().as_bytes())),
            )
            .field(
                "model_purpose",
                &self
                    .model_purpose
                    .as_ref()
                    .map(|purpose| Fingerprint::of(purpose.as_bytes())),
            )
            .field("model_revision", &self.model_revision)
            .field("sensitivity", &self.sensitivity)
            .field("lossless", &self.lossless)
            .finish()
    }
}

impl SummaryProvenance {
    /// Attaches neutral lossless-summary metadata.
    pub fn with_lossless(mut self, lossless: LosslessSummaryProvenance) -> Self {
        self.lossless = Some(lossless);
        self
    }

    /// Validates the producer/provenance shape required by history projection.
    /// Legacy artifact-backed summaries retain their model requirements;
    /// deterministic lossless summaries do not acquire a fabricated model
    /// requirement.
    pub fn validate_for_projection(&self) -> Result<(), SummaryProvenanceError> {
        if !bounded_identity(self.summary.as_str())
            || self
                .covers
                .iter()
                .any(|cover| !bounded_identity(cover.as_str()))
        {
            return Err(SummaryProvenanceError::MissingIdentity);
        }
        let mut covered = BTreeSet::new();
        if self.covers.is_empty()
            || self
                .covers
                .iter()
                .any(|cover| !covered.insert(cover.as_str()))
            || self.covers.iter().any(|cover| cover == &self.summary)
            || (self.lossless.is_none() && !canonical_cover_order(&self.covers))
        {
            return Err(SummaryProvenanceError::CoverageMismatch);
        }
        if !bounded_revision(&self.policy_revision) {
            return Err(SummaryProvenanceError::RevisionMismatch);
        }

        if let Some(lossless) = &self.lossless {
            if self.source_artifact.is_some() {
                return Err(SummaryProvenanceError::MixedProvenance);
            }
            if self.policy_revision != lossless.policy_revision {
                return Err(SummaryProvenanceError::RevisionMismatch);
            }
            if self.sensitivity != Some(lossless.classification.sensitivity) {
                return Err(SummaryProvenanceError::ClassificationMismatch);
            }
            if self.covers.len() as u64 != lossless.covered_count
                || !canonical_lossless_covers(
                    &self.covers,
                    lossless.source_range_start,
                    lossless.source_range_end,
                )
            {
                return Err(SummaryProvenanceError::CoverageMismatch);
            }
            if self.sensitivity == Some(Sensitivity::Secret)
                || lossless.classification.sensitivity == Sensitivity::Secret
            {
                return Err(SummaryProvenanceError::SecretSource);
            }
            lossless.validate()?;
            match &lossless.producer {
                LosslessSummaryProducer::Deterministic { .. } => {
                    if self.model_purpose.is_some() || self.model_revision.is_some() {
                        return Err(SummaryProvenanceError::MixedProvenance);
                    }
                }
                LosslessSummaryProducer::Model {
                    model_revision,
                    purpose,
                    ..
                } => {
                    if self.model_purpose.as_deref() != Some(purpose.as_str())
                        || self.model_revision.as_ref() != Some(model_revision)
                    {
                        return Err(SummaryProvenanceError::MixedProvenance);
                    }
                }
            }
            return Ok(());
        }

        if self.source_artifact.is_none()
            || self
                .model_purpose
                .as_deref()
                .is_none_or(|purpose| !bounded_metadata(purpose))
            || self
                .model_revision
                .as_ref()
                .is_none_or(|revision| !bounded_revision(revision))
            || self.sensitivity == Some(Sensitivity::Secret)
        {
            return Err(SummaryProvenanceError::MissingLegacyMetadata);
        }
        Ok(())
    }
}

/// Checks that the outer fragment ids are unique and retain the canonical
/// source order. LCM projections use `history:<sequence>` ids; those must be
/// compared numerically rather than lexicographically (`history:10` follows
/// `history:9`). Other host fragment ids retain their existing ordered-id
/// contract and are checked for strict deterministic ordering.
fn canonical_lossless_covers(
    covers: &[FragmentId],
    source_range_start: u64,
    source_range_end: u64,
) -> bool {
    let mut seen = BTreeSet::new();
    if covers.iter().any(|cover| !seen.insert(cover.as_str())) {
        return false;
    }

    let all_history_ids = covers
        .iter()
        .all(|cover| cover.as_str().starts_with("history:"));
    if !all_history_ids
        && covers
            .iter()
            .any(|cover| cover.as_str().starts_with("history:"))
    {
        return false;
    }
    if all_history_ids {
        return covers.iter().enumerate().all(|(offset, cover)| {
            let Some(sequence) = cover
                .as_str()
                .strip_prefix("history:")
                .and_then(|value| value.parse::<u64>().ok())
            else {
                return false;
            };
            let Some(offset) = u64::try_from(offset).ok() else {
                return false;
            };
            source_range_start
                .checked_add(offset)
                .is_some_and(|expected| expected == sequence)
                && sequence <= source_range_end
        });
    }

    covers
        .windows(2)
        .all(|window| window[0].as_str() < window[1].as_str())
}

fn canonical_cover_order(covers: &[FragmentId]) -> bool {
    let all_history_ids = covers
        .iter()
        .all(|cover| cover.as_str().starts_with("history:"));
    if all_history_ids {
        let mut sequences = Vec::with_capacity(covers.len());
        for cover in covers {
            let Some(sequence) = cover
                .as_str()
                .strip_prefix("history:")
                .and_then(|value| value.parse::<u64>().ok())
            else {
                return false;
            };
            sequences.push(sequence);
        }
        return sequences.windows(2).all(|window| window[0] < window[1]);
    }
    covers
        .windows(2)
        .all(|window| window[0].as_str() < window[1].as_str())
}

/// What one compaction pass actually did.
///
/// An empty outcome ([`CompactionOutcome::is_noop`]) is what a caller should
/// see when compaction runs again on a fragment set already at or under the
/// low watermark: nothing eligible was left to evict, bound, or summarize.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionOutcome {
    /// Optional fragments evicted outright (never touched again).
    pub evicted: Vec<FragmentId>,
    /// Fragments whose content was shrunk in place: stripped of prior-turn
    /// reasoning, or optional tool-result/history content bounded or elided.
    pub bounded: Vec<FragmentId>,
    /// Summaries created this pass, with their provenance.
    pub summarized: Vec<SummaryProvenance>,
    /// Input tokens reclaimed between the rejected and accepted plans.
    ///
    /// The authoritative planner populates this from its two budget reports;
    /// direct compactor callers populate it from their supplied sizer.
    #[serde(default)]
    pub reclaimed_tokens: u32,
}

/// One owned compaction result. Content and provenance cannot be observed
/// independently or leak from a previous request/session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionResult {
    /// The replacement fragments.
    pub fragments: Vec<ContextFragment>,
    /// Exactly what this replacement changed.
    pub outcome: CompactionOutcome,
}

impl CompactionOutcome {
    /// Whether this pass changed nothing at all.
    pub fn is_noop(&self) -> bool {
        self.evicted.is_empty() && self.bounded.is_empty() && self.summarized.is_empty()
    }
}

/// Host-configured compaction thresholds, character bounds and identity.
/// The low watermark is a soft target, not the hard input budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionPolicy {
    /// This policy's own revision, folded into a plan's
    /// [`crate::plan::PlanInputs`] by the runtime under the key
    /// `"compaction_policy"`.
    pub revision: RegistryRevision,
    /// Input-token trigger for [`StructuralCompactor::maybe_compact`] only.
    /// The planner uses the hard input budget instead.
    pub high_watermark: u32,
    /// Compaction targets this many input tokens or fewer. Clamped to never
    /// exceed `high_watermark`.
    pub low_watermark: u32,
    /// Maximum characters in shortened user text, including the omission marker.
    pub user_bound_chars: usize,
    /// Maximum characters in shortened assistant text, including the marker.
    pub assistant_bound_chars: usize,
    /// Maximum characters in shortened tool-result text, including the marker.
    pub tool_result_bound_chars: usize,
}

impl CompactionPolicy {
    /// A policy with the given watermarks. `low_watermark` is clamped to
    /// `high_watermark` if given larger, since a low watermark above the
    /// trigger point would defeat the point of having one.
    pub fn new(revision: RegistryRevision, high_watermark: u32, low_watermark: u32) -> Self {
        Self {
            revision,
            high_watermark,
            low_watermark: low_watermark.min(high_watermark),
            user_bound_chars: 4_000,
            assistant_bound_chars: 1_000,
            tool_result_bound_chars: 200,
        }
    }
}

/// Why a compaction candidate was rejected rather than silently applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionErrorKind {
    /// The candidate result is missing a fragment that was required.
    RequiredContentDropped,
    /// A required fragment retained its id but its content or metadata changed.
    RequiredContentModified,
    /// The candidate result leaves a tool call or result unmatched.
    InvalidPairing,
    /// A `Sensitivity::Secret` fragment was covered by a new summary.
    SecretSummarized,
    /// A summary carried incomplete or inconsistent provenance metadata.
    InvalidSummaryProvenance,
}

impl CompactionErrorKind {
    /// A stable lowercase slug.
    pub fn as_str(self) -> &'static str {
        match self {
            CompactionErrorKind::RequiredContentDropped => "required_content_dropped",
            CompactionErrorKind::RequiredContentModified => "required_content_modified",
            CompactionErrorKind::InvalidPairing => "invalid_pairing",
            CompactionErrorKind::SecretSummarized => "secret_summarized",
            CompactionErrorKind::InvalidSummaryProvenance => "invalid_summary_provenance",
        }
    }
}

/// A structured, actionable compaction failure — returned instead of a
/// silently degraded plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionError {
    /// The failure classification.
    pub kind: CompactionErrorKind,
    /// A redaction-safe, actionable explanation.
    pub message: String,
    /// The offending fragment, when the failure names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragment: Option<FragmentId>,
}

impl CompactionError {
    /// A required fragment is missing from the candidate result.
    pub fn required_content_dropped(fragment: FragmentId) -> Self {
        Self {
            kind: CompactionErrorKind::RequiredContentDropped,
            message: format!("required fragment `{fragment}` was dropped by compaction"),
            fragment: Some(fragment),
        }
    }

    /// A required fragment was retained under the same id but modified.
    pub fn required_content_modified(fragment: FragmentId) -> Self {
        Self {
            kind: CompactionErrorKind::RequiredContentModified,
            message: format!("required fragment `{fragment}` was modified by compaction"),
            fragment: Some(fragment),
        }
    }

    /// The candidate result leaves a tool call or result unmatched.
    pub fn invalid_pairing(message: impl Into<String>) -> Self {
        Self {
            kind: CompactionErrorKind::InvalidPairing,
            message: message.into(),
            fragment: None,
        }
    }

    /// A `Sensitivity::Secret` fragment was covered by a new summary.
    pub fn secret_summarized(fragment: FragmentId) -> Self {
        Self {
            kind: CompactionErrorKind::SecretSummarized,
            message: format!("secret fragment `{fragment}` must never be summarized"),
            fragment: Some(fragment),
        }
    }

    /// A summary omitted or contradicted its required provenance metadata.
    /// The underlying validation error is static and carries no opaque ids.
    pub fn invalid_summary_provenance(error: SummaryProvenanceError) -> Self {
        Self {
            kind: CompactionErrorKind::InvalidSummaryProvenance,
            message: error.to_string(),
            fragment: None,
        }
    }
}

impl fmt::Display for CompactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.message)
    }
}

impl std::error::Error for CompactionError {}

/// Rejects a compaction candidate that dropped required content, left a
/// tool-call/result pairing unmatched, or folded a `Sensitivity::Secret`
/// fragment into a summary — the hard rules every compaction result must
/// satisfy, checked independently of how the candidate was produced.
pub fn validate_compacted(
    original: &[ContextFragment],
    candidate: &[ContextFragment],
    outcome: &CompactionOutcome,
) -> Result<(), CompactionError> {
    for fragment in original.iter().filter(|f| f.is_required()) {
        let Some(retained) = candidate
            .iter()
            .find(|candidate| candidate.id == fragment.id)
        else {
            return Err(CompactionError::required_content_dropped(
                fragment.id.clone(),
            ));
        };
        if retained != fragment {
            return Err(CompactionError::required_content_modified(
                fragment.id.clone(),
            ));
        }
    }

    if let Err(err) = validate_pairing(candidate) {
        return Err(CompactionError::invalid_pairing(err.message));
    }

    // A grouped conversation turn is removed or retained as a unit. This is
    // stricter than call/result pairing alone: it also prevents a compactor
    // from keeping one result while replacing an adjacent result or assistant
    // message from the same parallel exchange.
    let mut original_groups: BTreeMap<&str, BTreeSet<&FragmentId>> = BTreeMap::new();
    for fragment in original {
        if let Some(group) = &fragment.conversation_group {
            original_groups
                .entry(group.as_str())
                .or_default()
                .insert(&fragment.id);
        }
    }
    for (group, ids) in original_groups {
        let retained = ids
            .iter()
            .filter(|id| candidate.iter().any(|fragment| &fragment.id == **id))
            .count();
        if retained != 0 && retained != ids.len() {
            return Err(CompactionError::invalid_pairing(format!(
                "conversation group `{group}` retained {retained} of {} fragments",
                ids.len()
            )));
        }
    }

    for summary in &outcome.summarized {
        for covered in &summary.covers {
            let was_secret = original
                .iter()
                .any(|f| &f.id == covered && f.sensitivity == Sensitivity::Secret);
            if was_secret {
                return Err(CompactionError::secret_summarized(covered.clone()));
            }
        }
        if let Err(error) = summary.validate_for_projection() {
            return Err(CompactionError::invalid_summary_provenance(error));
        }
    }

    Ok(())
}

/// The summed estimated token cost of `fragments` under `sizer` — the
/// quantity [`StructuralCompactor::maybe_compact`] compares against the
/// policy's watermarks.
pub fn total_input_tokens(fragments: &[ContextFragment], sizer: &dyn RequestSizer) -> u32 {
    total_tokens_with(fragments, &|fragment| sizer.size_fragment(fragment))
}

fn total_tokens_with(
    fragments: &[ContextFragment],
    size_of: &dyn Fn(&ContextFragment) -> u32,
) -> u32 {
    fragments
        .iter()
        .fold(0u32, |acc, fragment| acc.saturating_add(size_of(fragment)))
}

fn text_len(fragment: &ContextFragment) -> usize {
    fragment.content.text_for_sizing().chars().count()
}

/// A fragment's approximate token cost when no [`RequestSizer`] is
/// available — the situation [`Compactor::compact`] is in, since the trait
/// is not handed one. Prefers the contributor's own
/// [`ContextFragment::token_hint`] and otherwise falls back to the same
/// characters-per-token ratio [`crate::sizing::CharRatioSizer`] uses by
/// default.
fn fallback_token_estimate(fragment: &ContextFragment) -> u32 {
    fragment
        .token_hint
        .unwrap_or_else(|| (text_len(fragment) as u32).div_ceil(DEFAULT_CHARS_PER_TOKEN))
}

fn is_unsigned_reasoning(part: &ContentPart) -> bool {
    matches!(
        part,
        ContentPart::Reasoning {
            signature: None,
            ..
        }
    )
}

/// Apply one character budget across all text parts, without moving text
/// across a tool call or modifying the surrounding structured content.
fn truncate_fragment(fragment: &mut ContextFragment, max_chars: usize) -> bool {
    const MARKER: &str = "... [truncated by compaction] ...";
    let mut texts = Vec::new();
    match &mut fragment.content {
        FragmentContent::Text(text) => texts.push(text),
        FragmentContent::Message(message) => {
            for part in &mut message.content {
                match part {
                    ContentPart::Text { text } => texts.push(text),
                    ContentPart::ToolResult(block) => {
                        for inner in &mut block.content {
                            if let ContentPart::Text { text } = inner {
                                texts.push(text);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        FragmentContent::Tool(_) => return false,
    }
    // Reserve the separators used by Message::joined_text as well.
    let separators = texts.len().saturating_sub(1);
    let len = texts.iter().map(|text| text.chars().count()).sum::<usize>();
    let limit = max_chars.saturating_sub(separators);
    if len <= limit {
        return false;
    }
    let marker = if limit >= MARKER.len() + 2 {
        MARKER
    } else if limit > 0 {
        "…"
    } else {
        ""
    };
    let keep = limit - marker.chars().count();
    let head = keep.div_ceil(2);
    let tail_start = len - keep / 2;
    let mut offset = 0;
    let mut omission = marker;
    for text in texts {
        let end = offset + text.chars().count();
        if end > head && offset < tail_start {
            let from = head.saturating_sub(offset);
            let to = tail_start - offset;
            let byte_at = |n| text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
            text.replace_range(byte_at(from)..byte_at(to), omission);
            omission = "";
        }
        offset = end;
    }
    true
}

/// Stage 0: strips unsigned [`ContentPart::Reasoning`] parts from optional
/// message fragments that either precede the last `Role::User` message
/// fragment or strictly precede a later fragment in
/// [`ContextLane::Conversation`], provided at least one other part remains so
/// no empty message is produced. Signed blocks are provider-required
/// continuation content and remain exact. The fragment itself always survives,
/// so a required fragment or a tool-call/result pairing cannot be lost here.
fn stage_strip_prior_reasoning(
    fragments: &mut [ContextFragment],
    size_of: &dyn Fn(&ContextFragment) -> u32,
    target: u32,
    outcome: &mut CompactionOutcome,
) {
    if total_tokens_with(fragments, size_of) <= target {
        return;
    }
    let last_user = fragments.iter().rposition(
        |f| matches!(&f.content, FragmentContent::Message(message) if message.role == Role::User),
    );
    let last_conversation = fragments
        .iter()
        .rposition(|f| f.position.lane == ContextLane::Conversation);
    for index in 0..fragments.len() {
        let fragment = &mut fragments[index];
        if fragment.is_required() {
            continue;
        }
        let eligible = last_user.is_some_and(|lu| index < lu)
            || (fragment.position.lane == ContextLane::Conversation
                && last_conversation.is_some_and(|lc| index < lc));
        if !eligible {
            continue;
        }
        let FragmentContent::Message(message) = &mut fragment.content else {
            continue;
        };
        let has_unsigned = message.content.iter().any(is_unsigned_reasoning);
        let has_other_part = message
            .content
            .iter()
            .any(|part| !is_unsigned_reasoning(part));
        if has_unsigned && has_other_part {
            message.content.retain(|part| !is_unsigned_reasoning(part));
            outcome.bounded.push(fragment.id.clone());
            if total_tokens_with(fragments, size_of) <= target {
                return;
            }
        }
    }
}

/// Stage 1: evicts optional, unpaired `Memory`/`Retrieval`/`Continuation`
/// fragments outright — content with no summarization value — lowest
/// [`ContextFragment::sort_key`] (oldest/least important) first.
///
/// A fragment in a conversation group stays: a sent note kept beside its
/// response belongs to that turn, and a group is only ever removed whole.
fn stage_evict(
    fragments: &mut Vec<ContextFragment>,
    size_of: &dyn Fn(&ContextFragment) -> u32,
    target: u32,
    outcome: &mut CompactionOutcome,
) {
    loop {
        if total_tokens_with(fragments.as_slice(), size_of) <= target {
            return;
        }
        let victim = fragments
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                f.requirement == Requirement::Optional
                    && f.position.lane != ContextLane::Conversation
                    && f.conversation_group.is_none()
                    && f.pairing_ids().is_empty()
                    && matches!(
                        f.kind,
                        FragmentKind::Memory | FragmentKind::Retrieval | FragmentKind::Continuation
                    )
            })
            .min_by(|(_, a), (_, b)| a.sort_key().cmp(&b.sort_key()))
            .map(|(index, _)| index);
        let Some(index) = victim else { return };
        let removed = fragments.remove(index);
        outcome.evicted.push(removed.id);
    }
}

/// Visit each candidate once, in reclaim order, even when the sizer reports
/// no savings. A required peer protects the whole exchange from bounding.
fn truncate_oversized<K: Ord + Copy>(
    fragments: &mut [ContextFragment],
    size_of: &dyn Fn(&ContextFragment) -> u32,
    target: u32,
    outcome: &mut CompactionOutcome,
    rank_and_bound: impl Fn(&ContextFragment) -> Option<(K, usize)>,
) {
    if total_tokens_with(fragments, size_of) <= target {
        return;
    }
    let required_pairings: BTreeSet<_> = fragments
        .iter()
        .filter(|f| f.is_required())
        .flat_map(ContextFragment::pairing_ids)
        .collect();
    let mut candidates: Vec<_> = fragments
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.is_required())
        .filter_map(|(i, f)| {
            let (rank, bound) = rank_and_bound(f)?;
            f.pairing_ids()
                .is_disjoint(&required_pairings)
                .then_some((rank, i, bound))
        })
        .collect();
    candidates.sort_by_key(|&(rank, i, _)| (rank, fragments[i].sort_key()));
    for (_, i, bound) in candidates {
        let fragment = &mut fragments[i];
        if truncate_fragment(fragment, bound) {
            if !outcome.bounded.contains(&fragment.id) {
                outcome.bounded.push(fragment.id.clone());
            }
            if total_tokens_with(fragments, size_of) <= target {
                break;
            }
        }
    }
}

/// Protect the two newest historical turns. Only historical user messages
/// start turns, not host notes, injected messages or intra-turn exchanges.
fn recent_messages(fragments: &[ContextFragment]) -> BTreeSet<FragmentId> {
    let mut history: Vec<_> = fragments
        .iter()
        .filter(|f| f.kind == FragmentKind::History && !f.is_required())
        .collect();
    history.sort_by_key(|f| f.sort_key());
    let mut groups = BTreeSet::new();
    let mut ungrouped = None;
    let mut turns = 0;
    for f in history.iter().rev() {
        if !matches!(
            &f.content,
            FragmentContent::Message(Message {
                role: Role::User,
                ..
            })
        ) {
            continue;
        }
        if let Some(group) = &f.conversation_group {
            if !groups.insert(group) {
                continue;
            }
        } else {
            ungrouped = Some(f.sort_key());
        }
        turns += 1;
        if turns == 2 {
            break;
        }
    }
    history
        .into_iter()
        .filter(|f| match &f.conversation_group {
            Some(group) => groups.contains(group),
            None => ungrouped.is_some_and(|start| f.sort_key() >= start),
        })
        .map(|f| f.id.clone())
        .collect()
}

/// Stage 4 (hard-budget rescue only): iteratively evicts the oldest complete
/// optional conversation group until the sized total fits `target` (the hard
/// `input_budget`) or no evictable group remains.
///
/// A conversation group is evictable only when:
/// - it holds none of the `protected` fragments, and every fragment in the
///   group is [`Requirement::Optional`] and never
///   [`FragmentKind::UserInput`], and
/// - every fragment in `fragments` sharing any `pairing_ids()` with the group
///   also belongs to that same group (preserving atomic tool-call/result
///   closure).
fn stage_evict_conversation_groups(
    fragments: &mut Vec<ContextFragment>,
    size_of: &dyn Fn(&ContextFragment) -> u32,
    target: u32,
    outcome: &mut CompactionOutcome,
    protected: &BTreeSet<FragmentId>,
) {
    loop {
        if total_tokens_with(fragments.as_slice(), size_of) <= target {
            return;
        }

        let mut groups: BTreeMap<ConversationGroupId, BTreeSet<usize>> = BTreeMap::new();
        let mut pairing_members: BTreeMap<ToolCallId, BTreeSet<usize>> = BTreeMap::new();
        for (index, fragment) in fragments.iter().enumerate() {
            if let Some(group) = &fragment.conversation_group {
                groups.entry(group.clone()).or_default().insert(index);
            }
            for call_id in fragment.pairing_ids() {
                pairing_members.entry(call_id).or_default().insert(index);
            }
        }

        let victim_indices = groups
            .values()
            .filter(|members| {
                members.iter().all(|&idx| {
                    let fragment = &fragments[idx];
                    fragment.requirement == Requirement::Optional
                        && fragment.kind != FragmentKind::UserInput
                        && !protected.contains(&fragment.id)
                }) && members.iter().all(|&idx| {
                    fragments[idx].pairing_ids().iter().all(|call_id| {
                        pairing_members
                            .get(call_id)
                            .is_some_and(|peers| peers.iter().all(|peer| members.contains(peer)))
                    })
                })
            })
            .filter_map(|members| {
                let oldest_index = members
                    .iter()
                    .copied()
                    .min_by(|&a, &b| fragments[a].sort_key().cmp(&fragments[b].sort_key()))?;
                Some((oldest_index, members))
            })
            .min_by(|(a_idx, _), (b_idx, _)| {
                fragments[*a_idx]
                    .sort_key()
                    .cmp(&fragments[*b_idx].sort_key())
            })
            .map(|(_, members)| members.clone());

        let Some(victim_indices) = victim_indices else {
            return;
        };

        let mut evicted_ids = Vec::with_capacity(victim_indices.len());
        let mut evicted_set = BTreeSet::new();
        let mut retained = Vec::with_capacity(fragments.len().saturating_sub(victim_indices.len()));
        for (index, fragment) in fragments.drain(..).enumerate() {
            if victim_indices.contains(&index) {
                evicted_set.insert(fragment.id.clone());
                evicted_ids.push(fragment.id);
            } else {
                retained.push(fragment);
            }
        }
        *fragments = retained;
        outcome.bounded.retain(|id| !evicted_set.contains(id));
        outcome.evicted.extend(evicted_ids);
    }
}

/// Deterministic structural compaction. See the module documentation for
/// the distinction between the low watermark and the hard input budget.
#[derive(Debug, Clone)]
pub struct StructuralCompactor {
    policy: CompactionPolicy,
}

impl StructuralCompactor {
    /// Builds a compactor enforcing `policy`.
    pub fn new(policy: CompactionPolicy) -> Self {
        Self { policy }
    }

    /// The policy this compactor enforces.
    pub fn policy(&self) -> &CompactionPolicy {
        &self.policy
    }

    /// Compacts `fragments` toward the policy's low watermark if — and only
    /// if — their current size under `sizer` is at or beyond the high
    /// watermark. Below the high watermark, returns `fragments` unchanged
    /// with an empty outcome: this is what makes repeated compaction from an
    /// already-compacted state a no-op rather than a second rewrite.
    ///
    /// Fails with a structured [`CompactionError`] rather than returning a
    /// candidate that dropped required content, broke a tool-call/result
    /// pairing, or summarized a `Sensitivity::Secret` fragment.
    pub fn maybe_compact(
        &self,
        fragments: &[ContextFragment],
        sizer: &dyn RequestSizer,
    ) -> Result<CompactionResult, CompactionError> {
        let current = total_input_tokens(fragments, sizer);
        if current < self.policy.high_watermark {
            return Ok(CompactionResult {
                fragments: fragments.to_vec(),
                outcome: CompactionOutcome::default(),
            });
        }
        // No hard budget was supplied: never sacrifice messages to a watermark.
        self.run_structural_stages(fragments, &|f| sizer.size_fragment(f), current, u32::MAX)
    }

    fn run_structural_stages(
        &self,
        fragments: &[ContextFragment],
        size_of: &dyn Fn(&ContextFragment) -> u32,
        current: u32,
        hard_budget: u32,
    ) -> Result<CompactionResult, CompactionError> {
        let mut candidate = fragments.to_vec();
        let mut outcome = CompactionOutcome::default();

        let target = self.policy.low_watermark.min(hard_budget);
        stage_strip_prior_reasoning(&mut candidate, size_of, target, &mut outcome);
        stage_evict(&mut candidate, size_of, target, &mut outcome);
        truncate_oversized(&mut candidate, size_of, target, &mut outcome, |f| {
            (f.kind == FragmentKind::ToolResult)
                .then(|| (Reverse(size_of(f)), self.policy.tool_result_bound_chars))
        });

        if total_tokens_with(&candidate, size_of) > hard_budget {
            let recent = &recent_messages(&candidate);
            let messages = |newest| {
                move |f: &ContextFragment| {
                    if f.kind != FragmentKind::History || recent.contains(&f.id) != newest {
                        return None;
                    }
                    match &f.content {
                        FragmentContent::Message(m) if m.role == Role::Assistant => {
                            Some((0, self.policy.assistant_bound_chars))
                        }
                        FragmentContent::Message(m) if m.role == Role::User => {
                            Some((1, self.policy.user_bound_chars))
                        }
                        _ => None,
                    }
                }
            };
            truncate_oversized(
                &mut candidate,
                size_of,
                hard_budget,
                &mut outcome,
                messages(false),
            );
            stage_evict_conversation_groups(
                &mut candidate,
                size_of,
                hard_budget,
                &mut outcome,
                recent,
            );
            truncate_oversized(
                &mut candidate,
                size_of,
                hard_budget,
                &mut outcome,
                messages(true),
            );
            // Many short messages can overflow without one long enough to
            // shorten. Losing an old turn beats a session that cannot go on.
            stage_evict_conversation_groups(
                &mut candidate,
                size_of,
                hard_budget,
                &mut outcome,
                &BTreeSet::new(),
            );
        }
        if !outcome.is_noop() {
            validate_compacted(fragments, &candidate, &outcome)?;
            outcome.reclaimed_tokens =
                current.saturating_sub(total_tokens_with(&candidate, size_of));
        }
        Ok(CompactionResult {
            fragments: candidate,
            outcome,
        })
    }

    fn compact_for_budget(
        &self,
        fragments: &[ContextFragment],
        budget: &ContextBudget,
        size_of: &dyn Fn(&ContextFragment) -> u32,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        let current = total_tokens_with(fragments, size_of);
        if current <= budget.input_budget {
            return Ok(None);
        }
        let result =
            self.run_structural_stages(fragments, size_of, current, budget.input_budget)?;
        Ok((!result.outcome.is_noop()).then_some(result))
    }
}

/// The compaction decisions behind one committed plan, kept so the next plan
/// can reproduce them byte for byte.
///
/// Each request rebuilds its fragments from canonical history. Without a
/// memo, every over-budget request re-runs the structural stages from the
/// full history, and the set of bounded fragments shifts as history grows,
/// which rewrites the provider-visible prefix on almost every request.
/// Replay applies each stored replacement verbatim before the budget check.
/// It is session-local: a restored planner can compact anew
/// from canonical history, even when the policy revision has changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompactionMemo {
    entries: BTreeMap<FragmentId, MemoEntry>,
}

#[derive(Debug, Clone, PartialEq)]
struct MemoEntry {
    /// Identity of the uncompacted fragment the decision was made for.
    original: Fingerprint,
    /// The replacement content, or `None` when the fragment was evicted.
    replacement: Option<FragmentContent>,
}

/// Identity of a fragment's content for replay. Placement and cache class are
/// excluded: they can change between requests without changing a byte the
/// decision depends on.
fn memo_key(fragment: &ContextFragment) -> Fingerprint {
    let content =
        serde_json::to_vec(&fragment.content).expect("fragment content is JSON serializable");
    let mut bytes = Vec::with_capacity(content.len() + 64);
    bytes.extend_from_slice(fragment.id.as_str().as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(fragment.kind.as_str().as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(fragment.revision.as_str().as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(&content);
    Fingerprint::of(bytes)
}

impl CompactionMemo {
    /// Whether the memo holds no decision.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The number of fragments the memo replaces or evicts.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Records every fragment of `original` that `compacted` replaced or
    /// dropped. Fragments are matched by id.
    pub fn record(original: &[ContextFragment], compacted: &[ContextFragment]) -> Self {
        let retained: BTreeMap<&FragmentId, &ContextFragment> = compacted
            .iter()
            .map(|fragment| (&fragment.id, fragment))
            .collect();
        let mut entries = BTreeMap::new();
        for fragment in original {
            let replacement = match retained.get(&fragment.id) {
                None => None,
                Some(kept) if kept.content == fragment.content => continue,
                Some(kept) => Some(kept.content.clone()),
            };
            entries.insert(
                fragment.id.clone(),
                MemoEntry {
                    original: memo_key(fragment),
                    replacement,
                },
            );
        }
        Self { entries }
    }

    /// Applies the recorded decisions to `fragments`.
    ///
    /// A decision applies only to a fragment that is optional and whose
    /// content is unchanged since it was recorded. Returns `None` when no
    /// decision applies or when the replayed set fails [`validate_compacted`],
    /// so the caller falls back to a fresh compaction.
    pub fn replay(
        &self,
        fragments: &[ContextFragment],
    ) -> Option<(Vec<ContextFragment>, CompactionOutcome)> {
        if self.entries.is_empty() {
            return None;
        }
        let mut outcome = CompactionOutcome::default();
        let mut replayed = Vec::with_capacity(fragments.len());
        for fragment in fragments {
            let decision = self.entries.get(&fragment.id).filter(|entry| {
                fragment.requirement == Requirement::Optional
                    && entry.original == memo_key(fragment)
            });
            match decision.map(|entry| &entry.replacement) {
                None => replayed.push(fragment.clone()),
                Some(None) => outcome.evicted.push(fragment.id.clone()),
                Some(Some(content)) => {
                    let mut kept = fragment.clone();
                    kept.content = content.clone();
                    outcome.bounded.push(fragment.id.clone());
                    replayed.push(kept);
                }
            }
        }
        if outcome.is_noop() || validate_compacted(fragments, &replayed, &outcome).is_err() {
            return None;
        }
        Some((replayed, outcome))
    }
}

impl Compactor for StructuralCompactor {
    fn compact(
        &self,
        fragments: &[ContextFragment],
        _report: &BudgetReport,
        budget: &ContextBudget,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        self.compact_for_budget(fragments, budget, &fallback_token_estimate)
    }

    fn compact_with_sizer(
        &self,
        fragments: &[ContextFragment],
        _report: &BudgetReport,
        budget: &ContextBudget,
        sizer: &dyn RequestSizer,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        let size_of = |fragment: &ContextFragment| sizer.size_fragment(fragment);
        self.compact_for_budget(fragments, budget, &size_of)
    }
}

/// Bounded migration alias for the former, overstated name.
#[deprecated(
    since = "0.1.0",
    note = "use StructuralCompactor; semantic summaries are coordinated by agent_runtime::harness"
)]
pub type SemanticCompactor = StructuralCompactor;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use agent_runtime_core::catalog::{Modality, ModelLimits, ResolvedModelProfile};
    use agent_runtime_core::content::{ContentPart, Message, ToolCall, ToolResultBlock};
    use agent_runtime_core::ids::ToolCallId;
    use agent_runtime_core::provider::{Capabilities, ModelId};

    use crate::budget::{ContextErrorKind, ContextPolicy};
    use crate::fragment::FragmentSource;
    use crate::plan::PlanInputs;
    use crate::planner::ContextPlanner;
    use crate::sizing::CharRatioSizer;

    fn required_system(id: &str, text: &str) -> ContextFragment {
        ContextFragment::new(
            id,
            FragmentKind::SystemInstruction,
            FragmentSource::Host,
            RegistryRevision::from_content(text),
            FragmentContent::Text(text.to_owned()),
        )
    }

    fn user_input_fragment(id: &str, text: &str) -> ContextFragment {
        ContextFragment::new(
            id,
            FragmentKind::UserInput,
            FragmentSource::Host,
            RegistryRevision::from_content(text),
            FragmentContent::Text(text.to_owned()),
        )
    }

    fn memory_fragment(id: &str, text: &str) -> ContextFragment {
        ContextFragment::new(
            id,
            FragmentKind::Memory,
            FragmentSource::Host,
            RegistryRevision::from_content(text),
            FragmentContent::Text(text.to_owned()),
        )
        .optional()
    }

    fn history_fragment(id: &str, priority: i32, text: &str) -> ContextFragment {
        ContextFragment::new(
            id,
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::from_content(text),
            FragmentContent::Text(text.to_owned()),
        )
        .optional()
        .with_priority(priority)
    }

    fn message_history_fragment(id: &str, priority: i32, message: Message) -> ContextFragment {
        ContextFragment::new(
            id,
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new(id),
            FragmentContent::Message(message),
        )
        .optional()
        .with_priority(priority)
    }

    fn reasoning_part(text: &str) -> ContentPart {
        ContentPart::Reasoning {
            text: text.to_owned(),
            redacted: false,
            signature: None,
            producer: None,
        }
    }

    fn signed_reasoning_part(text: &str, signature: &str) -> ContentPart {
        ContentPart::Reasoning {
            text: text.to_owned(),
            redacted: true,
            signature: Some(signature.to_owned()),
            producer: None,
        }
    }

    fn text_for_token_count(tokens: u32) -> String {
        let sizer = CharRatioSizer::default();
        let overhead = sizer.message_framing_tokens;
        let content_tokens = tokens.saturating_sub(overhead);
        let chars = if content_tokens == 0 {
            0
        } else {
            sizer.chars_per_token * (content_tokens - 1) + 1
        };
        "x".repeat(chars as usize)
    }

    fn test_profile(
        context_tokens: u32,
        max_input_tokens: u32,
        max_output_tokens: u32,
    ) -> ResolvedModelProfile {
        ResolvedModelProfile {
            provider: "test".to_owned(),
            model: ModelId::new("test-model"),
            aliases: Vec::new(),
            limits: ModelLimits::new(context_tokens, max_input_tokens, max_output_tokens),
            input_modalities: vec![Modality::Text],
            output_modalities: vec![Modality::Text],
            capabilities: Capabilities::basic_streaming(),
            tokenizer: None,
            request_adapter: None,
            cache_policy: None,
            provenance: BTreeMap::new(),
        }
    }

    /// Requirement "Semantic context compaction" conformance: boundary.
    #[test]
    fn compaction_does_not_trigger_below_the_high_watermark_but_does_trigger_at_it() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 100, 50);
        let compactor = StructuralCompactor::new(policy);

        let below = vec![memory_fragment("mem", &text_for_token_count(99))];
        let result = compactor.maybe_compact(&below, &sizer).unwrap();
        assert!(result.outcome.is_noop());
        assert_eq!(result.fragments, below);

        let at = vec![memory_fragment("mem", &text_for_token_count(100))];
        let result = compactor.maybe_compact(&at, &sizer).unwrap();
        assert!(!result.outcome.is_noop());
        assert!(total_input_tokens(&result.fragments, &sizer) <= 50);
    }

    /// Requirement "Structural and semantic compaction are distinct":
    /// repeated structural compaction.
    #[test]
    fn compacting_twice_from_the_low_watermark_is_a_no_op() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 300, 100);
        let compactor = StructuralCompactor::new(policy);

        let fragments = vec![
            required_system("sys", "be helpful"),
            memory_fragment("mem", &text_for_token_count(350)),
        ];

        let once = compactor.maybe_compact(&fragments, &sizer).unwrap();
        assert!(!once.outcome.is_noop());
        assert!(total_input_tokens(&once.fragments, &sizer) <= 100);
        assert!(once.outcome.summarized.is_empty());

        let twice = compactor.maybe_compact(&once.fragments, &sizer).unwrap();
        assert!(twice.outcome.is_noop());
        assert_eq!(once.fragments, twice.fragments);
    }

    /// Requirement "Semantic context compaction" conformance: cannot-fit.
    /// Mirrors the planner's own "required content cannot fit" contract with
    /// the real `StructuralCompactor` attached, and proves it was never
    /// invoked (its outcome stays empty) since required-only content alone
    /// does not fit.
    #[test]
    fn required_content_that_cannot_fit_is_never_handed_to_the_compactor() {
        let profile = test_profile(300, 300, 50);
        let sizer = CharRatioSizer::default();
        let ctx_policy = ContextPolicy::new(RegistryRevision::new("policy-1"), 50, 0);
        let compaction_policy = CompactionPolicy::new(RegistryRevision::new("cp-1"), 10, 5);
        let compactor = StructuralCompactor::new(compaction_policy);
        let planner = ContextPlanner::new(&profile, &sizer, ctx_policy).with_compactor(&compactor);

        let huge_required = required_system("sys", &"x".repeat(4_000));
        let fragments = vec![huge_required, user_input_fragment("input", "hi")];

        let err = planner.plan(fragments).unwrap_err();
        assert_eq!(err.kind, ContextErrorKind::BudgetExceeded);
        assert!(err.message.contains("required content alone"));
    }

    /// Requirement "Semantic context compaction" conformance:
    /// policy-revision. The runtime is responsible for folding
    /// `CompactionPolicy::revision` into `PlanInputs`; this documents and
    /// tests that convention.
    #[test]
    fn a_changed_compaction_policy_revision_changes_the_plan_fingerprint() {
        let profile = test_profile(10_000, 10_000, 100);
        let sizer = CharRatioSizer::default();
        let ctx_policy = ContextPolicy::new(RegistryRevision::new("policy-1"), 100, 0);
        let planner = ContextPlanner::new(&profile, &sizer, ctx_policy);
        let fragments = vec![
            required_system("sys", "be helpful"),
            user_input_fragment("input", "hi"),
        ];
        let plan = planner.plan(fragments).unwrap();

        let policy_a = CompactionPolicy::new(RegistryRevision::new("policy-a"), 1_000, 500);
        let policy_b = CompactionPolicy::new(RegistryRevision::new("policy-b"), 1_000, 500);

        let plan_a = plan.clone().with_extra_revisions(
            PlanInputs::new().with("compaction_policy", policy_a.revision.as_str()),
        );
        let plan_b = plan.clone().with_extra_revisions(
            PlanInputs::new().with("compaction_policy", policy_b.revision.as_str()),
        );
        assert_ne!(plan_a.fingerprint(), plan_b.fingerprint());
    }

    #[test]
    fn validate_compacted_rejects_a_dropped_required_fragment() {
        let original = vec![required_system("sys", "be helpful")];
        let candidate: Vec<ContextFragment> = Vec::new();
        let err =
            validate_compacted(&original, &candidate, &CompactionOutcome::default()).unwrap_err();
        assert_eq!(err.kind, CompactionErrorKind::RequiredContentDropped);
        assert_eq!(err.fragment, Some(FragmentId::new("sys")));
    }

    #[test]
    fn validate_compacted_rejects_modified_required_content() {
        let original = vec![required_system("sys", "be helpful")];
        let candidate = vec![required_system("sys", "modified")];
        let err =
            validate_compacted(&original, &candidate, &CompactionOutcome::default()).unwrap_err();
        assert_eq!(err.kind, CompactionErrorKind::RequiredContentModified);
        assert_eq!(err.fragment, Some(FragmentId::new("sys")));
    }

    #[test]
    fn validate_compacted_rejects_an_unmatched_tool_call() {
        let call_id = ToolCallId::new("call-1");
        let call_message = Message::assistant(vec![ContentPart::ToolCall(ToolCall {
            id: call_id.clone(),
            name: "search".into(),
            arguments: serde_json::json!({}),
        })]);
        let call_fragment = ContextFragment::new(
            "call",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h1"),
            FragmentContent::Message(call_message),
        )
        .paired_with(call_id);
        let original = vec![call_fragment.clone()];
        let candidate = vec![call_fragment];
        let err =
            validate_compacted(&original, &candidate, &CompactionOutcome::default()).unwrap_err();
        assert_eq!(err.kind, CompactionErrorKind::InvalidPairing);
    }

    #[test]
    fn validate_compacted_rejects_a_summary_that_covers_a_secret_fragment() {
        let secret = ContextFragment::new(
            "secret-1",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h1"),
            FragmentContent::Text("sensitive".into()),
        )
        .optional()
        .with_sensitivity(Sensitivity::Secret);
        let original = vec![secret];
        let candidate: Vec<ContextFragment> = Vec::new();
        let outcome = CompactionOutcome {
            summarized: vec![SummaryProvenance {
                summary: FragmentId::new("summary-0"),
                covers: vec![FragmentId::new("secret-1")],
                policy_revision: RegistryRevision::new("p1"),
                source_artifact: None,
                model_purpose: None,
                model_revision: None,
                sensitivity: None,
                lossless: None,
            }],
            ..CompactionOutcome::default()
        };
        let err = validate_compacted(&original, &candidate, &outcome).unwrap_err();
        assert_eq!(err.kind, CompactionErrorKind::SecretSummarized);
    }

    #[test]
    fn validate_compacted_rejects_invalid_summary_provenance() {
        let original = vec![history_fragment("history-1", 1, "source")];
        let candidate = vec![history_fragment("summary-1", 2, "summary")];
        let outcome = CompactionOutcome {
            summarized: vec![SummaryProvenance {
                summary: FragmentId::new("summary-1"),
                covers: vec![FragmentId::new("history-1")],
                policy_revision: RegistryRevision::new("policy-1"),
                source_artifact: None,
                model_purpose: None,
                model_revision: None,
                sensitivity: None,
                lossless: None,
            }],
            ..CompactionOutcome::default()
        };
        let err = validate_compacted(&original, &candidate, &outcome).unwrap_err();
        assert_eq!(err.kind, CompactionErrorKind::InvalidSummaryProvenance);
        assert_eq!(
            err.message,
            "legacy artifact-backed summary provenance is incomplete"
        );
        assert!(err.fragment.is_none());
    }

    fn lossless_provenance(producer: LosslessSummaryProducer) -> LosslessSummaryProvenance {
        LosslessSummaryProvenance {
            timeline_id: "timeline-a".into(),
            node_id: "node-a".into(),
            dag_revision: 2,
            node_revision: 1,
            authorization_revision: RegistryRevision::new("binding-1"),
            store_revision: RegistryRevision::new("store-1"),
            store_view_revision: RegistryRevision::new("view-1"),
            source_range_start: 0,
            source_range_end: 1,
            covered_count: 2,
            source_tokens: 30,
            token_count: 12,
            source_fingerprint: Fingerprint::of("source"),
            policy_revision: RegistryRevision::new("policy-1"),
            algorithm_revision: RegistryRevision::new("algorithm-1"),
            sizer_revision: RegistryRevision::new("sizer-1"),
            summary_revision: RegistryRevision::new("summary-1"),
            classification: LosslessSummaryClassification::new(
                Sensitivity::Internal,
                TrustClass::UserContent,
            ),
            producer,
            child_node_ids: Vec::new(),
            operation_id: None,
            operation_fingerprint: None,
        }
    }

    #[test]
    fn deterministic_lossless_provenance_does_not_require_model_fields() {
        let lossless = lossless_provenance(LosslessSummaryProducer::Deterministic {
            algorithm_revision: RegistryRevision::new("algorithm-1"),
        });
        let provenance = SummaryProvenance {
            summary: FragmentId::new("summary-id"),
            covers: vec![FragmentId::new("history:0"), FragmentId::new("history:1")],
            policy_revision: RegistryRevision::new("policy-1"),
            source_artifact: None,
            model_purpose: None,
            model_revision: None,
            sensitivity: Some(Sensitivity::Internal),
            lossless: Some(lossless.clone()),
        };
        assert!(provenance.validate_for_projection().is_ok());
        assert!(
            serde_json::to_string(&provenance)
                .unwrap()
                .contains("source_fingerprint")
        );
        let debug = format!("{lossless:?}");
        assert!(debug.contains("timeline_id"));
        assert!(!debug.contains("timeline-a"));
        let outer_debug = format!("{provenance:?}");
        assert!(!outer_debug.contains("history:0"));
        assert!(!outer_debug.contains("summary-id"));
    }

    #[test]
    fn joined_classification_preserves_exact_revision_sets_without_fabrication() {
        let one =
            LosslessSummaryClassification::new(Sensitivity::Internal, TrustClass::UserContent)
                .with_guard_revisions(["guard-a"])
                .with_transformation_revisions(["transform-a"]);
        assert_eq!(one.guard_revision.as_deref(), Some("guard-a"));
        assert_eq!(
            one.transformation_revision
                .as_ref()
                .map(RegistryRevision::as_str),
            Some("transform-a")
        );

        let many = one
            .with_guard_revisions(["guard-b"])
            .with_transformation_revisions(["transform-b"]);
        assert!(many.guard_revision.is_none());
        assert!(many.transformation_revision.is_none());
        assert!(valid_classification(&many));
    }

    #[test]
    fn lossless_provenance_rejects_non_shrinking_or_incoherent_commit_metadata() {
        let mut lossless = lossless_provenance(LosslessSummaryProducer::Deterministic {
            algorithm_revision: RegistryRevision::new("algorithm-1"),
        });
        lossless.token_count = 0;
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::InvalidRange)
        );

        lossless.token_count = lossless.source_tokens;
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::InvalidRange)
        );

        lossless.token_count = 12;
        lossless.node_revision = lossless.dag_revision + 1;
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::InvalidRange)
        );

        lossless.node_revision = 1;
        lossless.operation_id = Some("operation-a".into());
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::InvalidRange)
        );

        lossless.operation_fingerprint = Some(Fingerprint::of("operation-a"));
        lossless.child_node_ids = vec!["child-a".into(), "child-a".into()];
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::InvalidRange)
        );

        lossless.child_node_ids.clear();
        lossless.store_revision = RegistryRevision::new(" ");
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::MissingIdentity)
        );
    }

    #[test]
    fn model_lossless_provenance_requires_purpose_and_escalation_metadata() {
        let lossless = lossless_provenance(LosslessSummaryProducer::Model {
            model_id: "summary-model".into(),
            model_revision: RegistryRevision::new("model-1"),
            purpose: "context.semantic_summary".into(),
            escalation_level: 1,
        });
        let mut provenance = SummaryProvenance {
            summary: FragmentId::new("summary-id"),
            covers: vec![FragmentId::new("history:0"), FragmentId::new("history:1")],
            policy_revision: RegistryRevision::new("policy-1"),
            source_artifact: None,
            model_purpose: Some("context.semantic_summary".into()),
            model_revision: Some(RegistryRevision::new("model-1")),
            sensitivity: Some(Sensitivity::Internal),
            lossless: Some(lossless.clone()),
        };
        assert!(provenance.validate_for_projection().is_ok());

        provenance.sensitivity = None;
        assert_eq!(
            provenance.validate_for_projection(),
            Err(SummaryProvenanceError::ClassificationMismatch)
        );
        provenance.sensitivity = Some(Sensitivity::Internal);
        provenance.model_purpose = Some("wrong-purpose".into());
        assert_eq!(
            provenance.validate_for_projection(),
            Err(SummaryProvenanceError::MixedProvenance)
        );
        provenance.model_purpose = Some("context.semantic_summary".into());
        provenance.model_revision = None;
        assert_eq!(
            provenance.validate_for_projection(),
            Err(SummaryProvenanceError::MixedProvenance)
        );
        provenance.model_revision = Some(RegistryRevision::new("model-1"));

        provenance.policy_revision = RegistryRevision::new("policy-other");
        assert_eq!(
            provenance.validate_for_projection(),
            Err(SummaryProvenanceError::RevisionMismatch)
        );
        provenance.policy_revision = RegistryRevision::new("policy-1");
        provenance.sensitivity = Some(Sensitivity::Public);
        assert_eq!(
            provenance.validate_for_projection(),
            Err(SummaryProvenanceError::ClassificationMismatch)
        );
        provenance.sensitivity = Some(Sensitivity::Internal);
        provenance.covers.reverse();
        assert_eq!(
            provenance.validate_for_projection(),
            Err(SummaryProvenanceError::CoverageMismatch)
        );

        provenance.covers = vec![FragmentId::new("history:10"), FragmentId::new("history:11")];
        {
            let lossless = provenance.lossless.as_mut().expect("lossless metadata");
            lossless.source_range_start = 10;
            lossless.source_range_end = 11;
        }
        assert!(provenance.validate_for_projection().is_ok());

        provenance.covers[1] = FragmentId::new("history:10");
        assert_eq!(
            provenance.validate_for_projection(),
            Err(SummaryProvenanceError::CoverageMismatch)
        );

        let lossless = provenance.lossless.as_mut().expect("lossless metadata");
        lossless.source_range_end = u64::MAX;
        lossless.covered_count = u64::MAX;
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::InvalidRange)
        );
    }

    #[test]
    fn lossless_identity_and_child_bounds_fail_closed() {
        let mut lossless = lossless_provenance(LosslessSummaryProducer::Deterministic {
            algorithm_revision: RegistryRevision::new("algorithm-1"),
        });
        lossless.timeline_id = "x".repeat(MAX_LOSSLESS_ID_CHARS + 1);
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::MissingIdentity)
        );

        let mut lossless = lossless_provenance(LosslessSummaryProducer::Deterministic {
            algorithm_revision: RegistryRevision::new("algorithm-1"),
        });
        lossless.child_node_ids = (0..=MAX_LOSSLESS_CHILD_IDS)
            .map(|index| format!("child-{index}"))
            .collect();
        assert_eq!(
            lossless.validate(),
            Err(SummaryProvenanceError::InvalidRange)
        );
    }

    #[test]
    fn a_secret_optional_history_fragment_is_never_folded_into_a_summary() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 100, 40);
        let compactor = StructuralCompactor::new(policy);

        let secret = history_fragment("secret", 1, &text_for_token_count(80))
            .with_sensitivity(Sensitivity::Secret);
        let other = history_fragment("other", 2, &text_for_token_count(40));
        let fragments = vec![secret.clone(), other];

        let result = compactor.maybe_compact(&fragments, &sizer).unwrap();
        assert!(result.fragments.iter().any(|f| f.id == secret.id));
        for provenance in &result.outcome.summarized {
            assert!(!provenance.covers.contains(&secret.id));
        }
        assert!(validate_compacted(&fragments, &result.fragments, &result.outcome).is_ok());
    }

    #[test]
    fn watermark_alone_leaves_long_messages_whole_even_above_the_low_target() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 200, 80);
        let compactor = StructuralCompactor::new(policy);
        let fragments = vec![
            message_history_fragment("user", 1, Message::user("u".repeat(10_000))),
            message_history_fragment(
                "answer",
                2,
                Message::text(Role::Assistant, "a".repeat(5_000)),
            ),
            user_input_fragment("now", "continue"),
        ];
        let result = compactor.maybe_compact(&fragments, &sizer).unwrap();
        assert!(result.outcome.is_noop());
        assert_eq!(result.fragments, fragments);
    }

    fn turn(id: &str, priority: i32, user: &str, assistant: &str) -> [ContextFragment; 2] {
        let group = ConversationGroupId::new(id);
        [
            message_history_fragment(&format!("{id}-u"), priority, Message::user(user))
                .in_conversation_group(group.clone()),
            message_history_fragment(
                &format!("{id}-a"),
                priority + 1,
                Message::text(Role::Assistant, assistant),
            )
            .in_conversation_group(group),
        ]
    }

    fn hard_compact(fragments: &[ContextFragment], input_budget: u32) -> CompactionResult {
        let compactor =
            StructuralCompactor::new(CompactionPolicy::new(RegistryRevision::new("cp"), 200, 100));
        let budget = ContextBudget {
            input_budget,
            output_reserve: 0,
            reasoning_reserve: 0,
            capability_budget: 0,
        };
        let sizer = CharRatioSizer::default();
        let report = BudgetReport::compute(fragments, &sizer, &budget);
        compactor
            .compact_with_sizer(fragments, &report, &budget, &sizer)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn hard_budget_bounds_by_role_then_age_and_replays_each_bound() {
        // Larger and lexically earlier messages are newer. Neither size nor
        // fragment id determines the order of message cuts.
        let mut fragments = Vec::from(turn(
            "z",
            1,
            &format!("始{}終", "文".repeat(9_998)),
            &"a".repeat(2_000),
        ));
        fragments.extend(turn("a", 3, &"b".repeat(12_000), &"c".repeat(3_000)));
        fragments.extend(turn("recent", 5, &"d".repeat(14_000), &"e".repeat(6_000)));
        fragments.extend(turn("last", 7, "question", "answer"));
        fragments.push(user_input_fragment("current", "go"));
        let total = total_input_tokens(&fragments, &CharRatioSizer::default());
        for (overage, expected) in [
            (1, vec!["z-a"]),
            (251, vec!["z-a", "a-a"]),
            (751, vec!["z-a", "a-a", "z-u"]),
        ] {
            let result = hard_compact(&fragments, total - overage);
            assert_eq!(
                result.outcome.bounded,
                expected
                    .into_iter()
                    .map(FragmentId::new)
                    .collect::<Vec<_>>()
            );
            assert_eq!(result.fragments[4..], fragments[4..]);
        }
        let result = hard_compact(&fragments, total - 751);
        let text = |index: usize| match &result.fragments[index].content {
            FragmentContent::Message(message) => message.joined_text(),
            _ => panic!("expected message"),
        };
        let user = text(0);
        assert_eq!(user.chars().count(), 4_000);
        assert!(user.starts_with("始文") && user.ends_with("文終"));
        assert!(user.contains("[truncated by compaction]"));
        assert_eq!(text(1).chars().count(), 1_000);
        let memo = CompactionMemo::record(&fragments, &result.fragments);
        assert_eq!(memo.replay(&fragments).unwrap().0, result.fragments);
    }

    #[test]
    fn whole_old_turns_go_before_the_last_two_are_shortened() {
        let mut fragments = Vec::from(turn("old", 1, "question", "answer"));
        fragments.extend(turn("recent", 3, &"x".repeat(6_000), &"y".repeat(2_000)));
        fragments.extend(turn("last", 5, &"z".repeat(8_000), "answer"));
        fragments.push(user_input_fragment("current", &"u".repeat(5_000)));
        for message in [Message::system("child result"), Message::user("host steer")] {
            fragments.push(
                ContextFragment::new(
                    format!("injected-{}", fragments.len()),
                    FragmentKind::History,
                    FragmentSource::History,
                    RegistryRevision::new("host-1"),
                    FragmentContent::Message(message),
                )
                .with_priority(10),
            );
        }
        let recent = total_input_tokens(&fragments[2..], &CharRatioSizer::default());
        let fits = hard_compact(&fragments, recent);
        assert_eq!(fits.fragments, fragments[2..]);
        assert!(fits.outcome.bounded.is_empty());
        let tight = hard_compact(&fragments, recent - 1);
        assert_eq!(
            tight.outcome.evicted,
            [FragmentId::new("old-u"), FragmentId::new("old-a")]
        );
        assert_eq!(tight.outcome.bounded, [FragmentId::new("recent-a")]);
        assert_eq!(tight.fragments[2..], fragments[4..]);
    }

    #[test]
    fn the_older_of_the_last_two_turns_goes_when_neither_can_be_shortened() {
        // Every message is under its bound, so shortening frees nothing.
        let mut fragments = turn("a", 0, &"u".repeat(600), &"x".repeat(800)).to_vec();
        fragments.extend(turn("b", 2, &"v".repeat(600), &"y".repeat(800)));
        fragments.push(user_input_fragment("now", &"n".repeat(600)));
        let whole = total_input_tokens(&fragments, &CharRatioSizer::default());
        let result = hard_compact(&fragments, whole - 10);
        let left: Vec<_> = result.fragments.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(left, ["b-u", "b-a", "now"], "{left:?}");
        assert!(result.outcome.bounded.is_empty());
    }

    #[test]
    fn an_unfit_multipart_message_is_bounded_once_then_rejected() {
        let mut message = Message::user(format!("head{}", "x".repeat(3_000)));
        message
            .content
            .push(ContentPart::text(format!("{}tail", "y".repeat(3_000))));
        let fragments = vec![
            message_history_fragment("multipart", 1, message),
            user_input_fragment("now", "continue"),
        ];
        let result = hard_compact(&fragments, 300);
        let FragmentContent::Message(message) = &result.fragments[0].content else {
            panic!("expected message")
        };
        let text = message.joined_text();
        assert!(text.starts_with("head") && text.ends_with("tail"));
        assert!(text.chars().count() <= 4_000 && text.contains("[truncated by compaction]"));
        let profile = test_profile(350, 350, 50);
        let sizer = CharRatioSizer::default();
        let compactor =
            StructuralCompactor::new(CompactionPolicy::new(RegistryRevision::new("cp"), 200, 100));
        let planner = ContextPlanner::new(
            &profile,
            &sizer,
            ContextPolicy::new(RegistryRevision::new("ctx"), 50, 0),
        )
        .with_compactor(&compactor);
        assert_eq!(
            planner.plan(fragments).unwrap_err().kind,
            ContextErrorKind::BudgetExceeded
        );
    }

    #[test]
    fn a_paired_tool_result_is_not_bounded_independently_of_its_call() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 200, 100);
        let compactor = StructuralCompactor::new(policy);

        let call_id = ToolCallId::new("call-1");
        let call_message = Message::assistant(vec![ContentPart::ToolCall(ToolCall {
            id: call_id.clone(),
            name: "search".into(),
            arguments: serde_json::json!({}),
        })]);
        let call_fragment = ContextFragment::new(
            "call",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h1"),
            FragmentContent::Message(call_message),
        )
        .paired_with(call_id.clone());

        let result_message = Message::tool_result(ToolResultBlock {
            call_id: call_id.clone(),
            name: "search".into(),
            content: vec![ContentPart::text("x".repeat(2_000))],
            is_error: false,
        });
        let result_fragment = ContextFragment::new(
            "result",
            FragmentKind::ToolResult,
            FragmentSource::Tool,
            RegistryRevision::new("r1"),
            FragmentContent::Message(result_message),
        )
        .optional()
        .paired_with(call_id);

        let fragments = vec![
            required_system("sys", "be helpful"),
            call_fragment,
            result_fragment,
        ];
        let result = compactor.maybe_compact(&fragments, &sizer).unwrap();

        assert!(result.outcome.bounded.is_empty());
        assert!(result.outcome.summarized.is_empty());
        assert_eq!(result.fragments, fragments);
        assert!(validate_compacted(&fragments, &result.fragments, &result.outcome).is_ok());
    }

    #[test]
    fn prior_turn_reasoning_is_stripped_first_and_the_rest_of_the_message_survives() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 100, 50);
        let compactor = StructuralCompactor::new(policy);

        let old_assistant = message_history_fragment(
            "old-assistant",
            1,
            Message::assistant(vec![
                reasoning_part(&"r".repeat(2_000)),
                ContentPart::text("the old answer"),
            ]),
        );
        let user = message_history_fragment("user-msg", 2, Message::user("next question"));

        let fragments = vec![old_assistant, user];
        let result = compactor.maybe_compact(&fragments, &sizer).unwrap();

        assert_eq!(
            result.outcome.bounded,
            vec![FragmentId::new("old-assistant")]
        );
        assert!(result.outcome.evicted.is_empty());
        assert!(result.outcome.summarized.is_empty());

        let stripped = result
            .fragments
            .iter()
            .find(|f| f.id == FragmentId::new("old-assistant"))
            .expect("the stripped fragment itself must survive");
        let FragmentContent::Message(message) = &stripped.content else {
            panic!("the stripped fragment must still be a message");
        };
        assert_eq!(message.content, vec![ContentPart::text("the old answer")]);
        assert!(total_input_tokens(&result.fragments, &sizer) <= 50);
        assert!(validate_compacted(&fragments, &result.fragments, &result.outcome).is_ok());
    }

    #[test]
    fn prior_signed_reasoning_is_not_stripped_or_elided() {
        let signed = signed_reasoning_part("", "opaque-signature");
        let old_assistant = message_history_fragment(
            "old-assistant",
            1,
            Message::assistant(vec![
                reasoning_part(&"u".repeat(2_000)),
                signed.clone(),
                ContentPart::text("the old answer"),
            ]),
        );
        let user = message_history_fragment("user-msg", 2, Message::user("next question"));
        let mut fragments = vec![old_assistant, user];
        let mut outcome = CompactionOutcome::default();

        stage_strip_prior_reasoning(&mut fragments, &fallback_token_estimate, 50, &mut outcome);

        let FragmentContent::Message(message) = &fragments[0].content else {
            panic!("history remains a message");
        };
        assert!(message.content.contains(&signed));
        assert!(message.content.iter().all(|part| {
            !matches!(
                part,
                ContentPart::Reasoning {
                    signature: None,
                    ..
                }
            )
        }));
        let mut with_long_text = message.clone();
        with_long_text
            .content
            .push(ContentPart::text("x".repeat(2_000)));
        fragments[0].content = FragmentContent::Message(with_long_text);
        let result = hard_compact(&fragments, 400);
        let FragmentContent::Message(bounded) = &result.fragments[0].content else {
            panic!("history remains a message")
        };
        assert!(bounded.content.contains(&signed));
        assert!(bounded.joined_text().chars().count() <= 1_000);
    }

    #[test]
    fn reasoning_after_the_last_user_message_survives_compaction() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 100, 50);
        let compactor = StructuralCompactor::new(policy);

        let current_reasoning = reasoning_part("current-turn thinking");
        let old_assistant = message_history_fragment(
            "old-assistant",
            1,
            Message::assistant(vec![
                reasoning_part(&"r".repeat(2_000)),
                ContentPart::text("old answer"),
            ]),
        );
        let user = message_history_fragment("user-msg", 2, Message::user("next question"));
        let current_assistant = message_history_fragment(
            "current-assistant",
            3,
            Message::assistant(vec![
                current_reasoning.clone(),
                ContentPart::text("working on it"),
            ]),
        );

        let fragments = vec![old_assistant, user, current_assistant];
        let result = compactor.maybe_compact(&fragments, &sizer).unwrap();

        assert_eq!(
            result.outcome.bounded,
            vec![FragmentId::new("old-assistant")]
        );
        let current = result
            .fragments
            .iter()
            .find(|f| f.id == FragmentId::new("current-assistant"))
            .expect("the current-turn fragment must survive");
        let FragmentContent::Message(message) = &current.content else {
            panic!("the current-turn fragment must still be a message");
        };
        assert!(message.content.contains(&current_reasoning));
        assert!(validate_compacted(&fragments, &result.fragments, &result.outcome).is_ok());
    }

    #[test]
    fn the_reasoning_strip_stage_is_a_no_op_when_already_at_or_under_target() {
        let old_assistant = message_history_fragment(
            "old-assistant",
            1,
            Message::assistant(vec![
                reasoning_part("prior thinking"),
                ContentPart::text("old answer"),
            ]),
        );
        let user = message_history_fragment("user-msg", 2, Message::user("next question"));

        let mut fragments = vec![old_assistant, user];
        let before = fragments.clone();
        let mut outcome = CompactionOutcome::default();
        stage_strip_prior_reasoning(
            &mut fragments,
            &fallback_token_estimate,
            u32::MAX,
            &mut outcome,
        );

        assert_eq!(fragments, before);
        assert!(outcome.is_noop());
    }

    #[test]
    fn stripping_reasoning_from_a_paired_tool_call_message_keeps_the_pairing_valid() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 100, 50);
        let compactor = StructuralCompactor::new(policy);

        let call_id = ToolCallId::new("call-1");
        let tool_call = ContentPart::ToolCall(ToolCall {
            id: call_id.clone(),
            name: "search".into(),
            arguments: serde_json::json!({}),
        });
        let call_fragment = ContextFragment::new(
            "call",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h1"),
            FragmentContent::Message(Message::assistant(vec![
                reasoning_part(&"r".repeat(2_000)),
                tool_call.clone(),
            ])),
        )
        .optional()
        .paired_with(call_id.clone());

        let result_fragment = ContextFragment::new(
            "result",
            FragmentKind::ToolResult,
            FragmentSource::Tool,
            RegistryRevision::new("r1"),
            FragmentContent::Message(Message::tool_result(ToolResultBlock {
                call_id: call_id.clone(),
                name: "search".into(),
                content: vec![ContentPart::text("found it")],
                is_error: false,
            })),
        )
        .optional()
        .paired_with(call_id);

        let user = message_history_fragment("user-msg", 2, Message::user("next question"));

        let fragments = vec![call_fragment, result_fragment, user];
        let result = compactor.maybe_compact(&fragments, &sizer).unwrap();

        assert_eq!(result.outcome.bounded, vec![FragmentId::new("call")]);
        let call = result
            .fragments
            .iter()
            .find(|f| f.id == FragmentId::new("call"))
            .expect("the paired call fragment must survive");
        let FragmentContent::Message(message) = &call.content else {
            panic!("the paired call fragment must still be a message");
        };
        assert_eq!(message.content, vec![tool_call]);
        assert!(validate_compacted(&fragments, &result.fragments, &result.outcome).is_ok());
    }

    #[test]
    fn stage_0_strips_intra_turn_unsigned_reasoning_only_when_other_parts_remain() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 150, 80);
        let compactor = StructuralCompactor::new(policy);

        let user = ContextFragment::new(
            "history:0",
            FragmentKind::UserInput,
            FragmentSource::History,
            RegistryRevision::new("h0"),
            FragmentContent::Message(Message::user("solve the bug")),
        )
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            0,
        ));
        let call_id = ToolCallId::new("call-1");
        let tool_call = ContentPart::ToolCall(ToolCall {
            id: call_id.clone(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "lib.rs"}),
        });
        let old_call = ContextFragment::new(
            "history:1",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h1"),
            FragmentContent::Message(Message::assistant(vec![
                reasoning_part(&"r".repeat(2_000)),
                tool_call.clone(),
            ])),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            1,
        ))
        .paired_with(call_id.clone());
        let old_result = ContextFragment::new(
            "history:2",
            FragmentKind::ToolResult,
            FragmentSource::Tool,
            RegistryRevision::new("h2"),
            FragmentContent::Message(Message::tool_result(ToolResultBlock {
                call_id,
                name: "read".into(),
                content: vec![ContentPart::text("ok")],
                is_error: false,
            })),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            2,
        ))
        .paired_with(ToolCallId::new("call-1"));
        let unsigned_only = ContextFragment::new(
            "history:3",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h3"),
            FragmentContent::Message(Message::assistant(vec![reasoning_part(
                "only unsigned thought",
            )])),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            3,
        ));
        let trailing_assistant = ContextFragment::new(
            "history:4",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h4"),
            FragmentContent::Message(Message::assistant(vec![
                reasoning_part("latest reasoning"),
                ContentPart::text("still working"),
            ])),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            4,
        ));

        let fragments = vec![
            user,
            old_call,
            old_result,
            unsigned_only.clone(),
            trailing_assistant.clone(),
        ];
        let result = compactor.maybe_compact(&fragments, &sizer).unwrap();

        let stripped = result
            .fragments
            .iter()
            .find(|f| f.id == FragmentId::new("history:1"))
            .expect("old call survives");
        let FragmentContent::Message(msg) = &stripped.content else {
            panic!("message expected");
        };
        assert_eq!(msg.content, vec![tool_call]);

        // Unsigned-only message must not become an empty message.
        let kept_unsigned_only = result
            .fragments
            .iter()
            .find(|f| f.id == FragmentId::new("history:3"))
            .expect("unsigned-only fragment survives");
        assert_eq!(kept_unsigned_only, &unsigned_only);

        // Trailing conversation fragment keeps its reasoning.
        let kept_trailing = result
            .fragments
            .iter()
            .find(|f| f.id == FragmentId::new("history:4"))
            .expect("trailing assistant survives");
        assert_eq!(kept_trailing, &trailing_assistant);
        assert!(validate_compacted(&fragments, &result.fragments, &result.outcome).is_ok());
    }

    #[test]
    fn optional_paired_tool_result_and_assistant_text_are_bounded_without_touching_tool_calls() {
        let sizer = CharRatioSizer::default();
        let policy = CompactionPolicy::new(RegistryRevision::new("p1"), 250, 120);
        let compactor = StructuralCompactor::new(policy);

        let call_id = ToolCallId::new("call-opt-1");
        let tool_call = ContentPart::ToolCall(ToolCall {
            id: call_id.clone(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "src/main.rs"}),
        });
        let call_fragment = ContextFragment::new(
            "call",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h1"),
            FragmentContent::Message(Message::assistant(vec![
                ContentPart::text("n".repeat(1_200)),
                tool_call.clone(),
            ])),
        )
        .optional()
        .paired_with(call_id.clone());

        let result_fragment = ContextFragment::new(
            "result",
            FragmentKind::ToolResult,
            FragmentSource::Tool,
            RegistryRevision::new("r1"),
            FragmentContent::Message(Message::tool_result(ToolResultBlock {
                call_id: call_id.clone(),
                name: "read".into(),
                content: vec![ContentPart::text("o".repeat(2_400))],
                is_error: false,
            })),
        )
        .optional()
        .paired_with(call_id);

        let fragments = vec![
            required_system("sys", "be helpful"),
            call_fragment,
            result_fragment,
        ];
        // Bounding the result alone gets under the hard budget, but not
        // down to the low watermark. The assistant text must still survive.
        let profile = test_profile(500, 500, 50);
        let context = ContextPolicy::new(RegistryRevision::new("ctx"), 50, 0);
        let plan = ContextPlanner::new(&profile, &sizer, context)
            .with_compactor(&compactor)
            .plan(fragments.clone())
            .unwrap();
        assert_eq!(
            plan.compaction_outcome().bounded,
            [FragmentId::new("result")]
        );
        assert_eq!(
            FragmentContent::Message(plan.messages()[1].clone()),
            fragments[1].content
        );
        let result = hard_compact(&fragments, 340);
        assert_eq!(
            result.outcome.bounded,
            [FragmentId::new("result"), FragmentId::new("call")]
        );

        let bounded_call = result
            .fragments
            .iter()
            .find(|f| f.id == FragmentId::new("call"))
            .expect("call survives");
        let FragmentContent::Message(call_msg) = &bounded_call.content else {
            panic!("message expected");
        };
        assert!(call_msg.content.contains(&tool_call));
        let ContentPart::Text { text } = &call_msg.content[0] else {
            panic!("text part expected");
        };
        assert_eq!(text.chars().count(), 1_000);

        let bounded_result = result
            .fragments
            .iter()
            .find(|f| f.id == FragmentId::new("result"))
            .expect("result survives");
        let FragmentContent::Message(res_msg) = &bounded_result.content else {
            panic!("message expected");
        };
        let ContentPart::ToolResult(block) = &res_msg.content[0] else {
            panic!("tool result block expected");
        };
        let ContentPart::Text { text } = &block.content[0] else {
            panic!("tool result text expected");
        };
        assert_eq!(text.chars().count(), 200);
        assert!(validate_compacted(&fragments, &result.fragments, &result.outcome).is_ok());
    }

    #[test]
    fn hard_budget_stage_4_evicts_oldest_optional_conversation_group_atomically_using_exact_sizer()
    {
        let sizer = CharRatioSizer::default();
        // Profile gives input_budget = 300 tokens (context 350 - output_reserve 50).
        let profile = test_profile(350, 350, 50);
        let ctx_policy = ContextPolicy::new(RegistryRevision::new("policy-1"), 50, 0);
        let compaction_policy = CompactionPolicy::new(RegistryRevision::new("cp-1"), 200, 150);
        let compactor = StructuralCompactor::new(compaction_policy);
        let planner = ContextPlanner::new(&profile, &sizer, ctx_policy).with_compactor(&compactor);

        let user = ContextFragment::new(
            "history:0",
            FragmentKind::UserInput,
            FragmentSource::History,
            RegistryRevision::new("h0"),
            FragmentContent::Message(Message::user("refactor the workspace")),
        )
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            0,
        ))
        .in_conversation_group(crate::fragment::ConversationGroupId::new("turn:0"));

        // Old parallel exchange whose ToolCall.arguments alone exceed budget.
        let c1a = ToolCallId::new("c1a");
        let c1b = ToolCallId::new("c1b");
        let ex1_call = ContextFragment::new(
            "history:1",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h1"),
            FragmentContent::Message(Message::assistant(vec![
                ContentPart::ToolCall(ToolCall {
                    id: c1a.clone(),
                    name: "write_file".into(),
                    arguments: serde_json::json!({"body": "a".repeat(1_200)}),
                }),
                ContentPart::ToolCall(ToolCall {
                    id: c1b.clone(),
                    name: "write_file".into(),
                    arguments: serde_json::json!({"body": "b".repeat(1_200)}),
                }),
            ])),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            1,
        ))
        .in_conversation_group(crate::fragment::ConversationGroupId::new(
            "turn:0:exchange:1",
        ))
        .paired_with_many([c1a.clone(), c1b.clone()]);
        let ex1_res_a = ContextFragment::new(
            "history:2",
            FragmentKind::ToolResult,
            FragmentSource::Tool,
            RegistryRevision::new("h2"),
            FragmentContent::Message(Message::tool_result(ToolResultBlock {
                call_id: c1a.clone(),
                name: "write_file".into(),
                content: vec![ContentPart::text("written a")],
                is_error: false,
            })),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            2,
        ))
        .in_conversation_group(crate::fragment::ConversationGroupId::new(
            "turn:0:exchange:1",
        ))
        .paired_with(c1a);
        let ex1_res_b = ContextFragment::new(
            "history:3",
            FragmentKind::ToolResult,
            FragmentSource::Tool,
            RegistryRevision::new("h3"),
            FragmentContent::Message(Message::tool_result(ToolResultBlock {
                call_id: c1b.clone(),
                name: "write_file".into(),
                content: vec![ContentPart::text("written b")],
                is_error: false,
            })),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            3,
        ))
        .in_conversation_group(crate::fragment::ConversationGroupId::new(
            "turn:0:exchange:1",
        ))
        .paired_with(c1b);

        // Newer optional exchange that still fits once ex1 is evicted.
        let c2 = ToolCallId::new("c2");
        let ex2_call = ContextFragment::new(
            "history:4",
            FragmentKind::History,
            FragmentSource::History,
            RegistryRevision::new("h4"),
            FragmentContent::Message(Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                id: c2.clone(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "lib.rs"}),
            })])),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            4,
        ))
        .in_conversation_group(crate::fragment::ConversationGroupId::new(
            "turn:0:exchange:4",
        ))
        .paired_with(c2.clone());
        let ex2_res = ContextFragment::new(
            "history:5",
            FragmentKind::ToolResult,
            FragmentSource::Tool,
            RegistryRevision::new("h5"),
            FragmentContent::Message(Message::tool_result(ToolResultBlock {
                call_id: c2.clone(),
                name: "read_file".into(),
                content: vec![ContentPart::text("ok")],
                is_error: false,
            })),
        )
        .optional()
        .with_position(crate::fragment::ContextPosition::new(
            crate::fragment::ContextLane::Conversation,
            5,
        ))
        .in_conversation_group(crate::fragment::ConversationGroupId::new(
            "turn:0:exchange:4",
        ))
        .paired_with(c2);

        let fragments = vec![
            required_system("sys", "be helpful"),
            user,
            ex1_call,
            ex1_res_a,
            ex1_res_b,
            ex2_call,
            ex2_res,
        ];

        // `maybe_compact` stays on Stages 0-3 and does NOT evict conversation groups.
        let soft = compactor.maybe_compact(&fragments, &sizer).unwrap();
        assert!(soft.outcome.evicted.is_empty());

        // Hard-budget planning rescues via Stage 4 atomic group eviction.
        let plan = planner
            .plan(fragments)
            .expect("hard-budget Stage 4 evicts oldest optional exchange group");
        assert!(plan.input_tokens() <= 300);
        let outcome = plan.compaction_outcome();
        assert_eq!(
            outcome.evicted,
            vec![
                FragmentId::new("history:1"),
                FragmentId::new("history:2"),
                FragmentId::new("history:3"),
            ]
        );
        // UserInput and newer optional exchange survive intact.
        let kept_ids: BTreeSet<&str> = plan
            .segments()
            .iter()
            .map(|s| s.fragment.as_str())
            .collect();
        assert!(kept_ids.contains("history:0"));
        assert!(kept_ids.contains("history:4"));
        assert!(kept_ids.contains("history:5"));
        assert!(!kept_ids.contains("history:1"));
        assert!(!kept_ids.contains("history:2"));
        assert!(!kept_ids.contains("history:3"));
    }

    #[test]
    fn compact_with_sizer_accounts_for_message_and_tool_framing_overhead() {
        // Build many small paired exchanges whose raw text is tiny (~120 tokens
        // under fallback_token_estimate) but whose CharRatioSizer framing cost
        // (4 tokens/msg + 6 tokens/call-or-result = 20 framing tokens per exchange)
        // exceeds the hard input budget of 250 tokens.
        let sizer = CharRatioSizer::default();
        let profile = test_profile(300, 300, 50); // input_budget = 250
        let ctx_policy = ContextPolicy::new(RegistryRevision::new("policy-1"), 50, 0);
        let compaction_policy = CompactionPolicy::new(RegistryRevision::new("cp-1"), 200, 200);
        let compactor = StructuralCompactor::new(compaction_policy);
        let planner = ContextPlanner::new(&profile, &sizer, ctx_policy).with_compactor(&compactor);

        let mut fragments = vec![
            required_system("sys", "ok"),
            ContextFragment::new(
                "history:0",
                FragmentKind::UserInput,
                FragmentSource::History,
                RegistryRevision::new("h0"),
                FragmentContent::Message(Message::user("go")),
            )
            .with_position(crate::fragment::ContextPosition::new(
                crate::fragment::ContextLane::Conversation,
                0,
            ))
            .in_conversation_group(ConversationGroupId::new("turn:0")),
        ];
        // 15 optional exchanges: raw text is ~2 tokens each (~30 tokens total),
        // far below 250 under fallback_token_estimate, yet ~24+ tokens each
        // (>360 tokens total) under CharRatioSizer framing.
        for step in 0..15u64 {
            let cid = ToolCallId::new(format!("f-{step}"));
            let group = ConversationGroupId::new(format!("turn:0:exchange:{}", step * 2 + 1));
            fragments.push(
                ContextFragment::new(
                    format!("history:{}", step * 2 + 1),
                    FragmentKind::History,
                    FragmentSource::History,
                    RegistryRevision::new(format!("c{step}")),
                    FragmentContent::Message(Message::assistant(vec![ContentPart::ToolCall(
                        ToolCall {
                            id: cid.clone(),
                            name: "t".into(),
                            arguments: serde_json::json!({}),
                        },
                    )])),
                )
                .optional()
                .with_position(crate::fragment::ContextPosition::new(
                    crate::fragment::ContextLane::Conversation,
                    step * 2 + 1,
                ))
                .in_conversation_group(group.clone())
                .paired_with(cid.clone()),
            );
            fragments.push(
                ContextFragment::new(
                    format!("history:{}", step * 2 + 2),
                    FragmentKind::ToolResult,
                    FragmentSource::Tool,
                    RegistryRevision::new(format!("r{step}")),
                    FragmentContent::Message(Message::tool_result(ToolResultBlock {
                        call_id: cid.clone(),
                        name: "t".into(),
                        content: vec![ContentPart::text("ok")],
                        is_error: false,
                    })),
                )
                .optional()
                .with_position(crate::fragment::ContextPosition::new(
                    crate::fragment::ContextLane::Conversation,
                    step * 2 + 2,
                ))
                .in_conversation_group(group)
                .paired_with(cid),
            );
        }

        // Verify fallback_token_estimate would have underestimated below 250!
        assert!(total_tokens_with(&fragments, &fallback_token_estimate) < 250);
        // Verify exact CharRatioSizer exceeds 250!
        assert!(total_input_tokens(&fragments, &sizer) > 250);

        let plan = planner
            .plan(fragments)
            .expect("compact_with_sizer must size framing accurately and fit input_budget");
        assert!(plan.input_tokens() <= 250);
        assert!(!plan.compaction_outcome().evicted.is_empty());
    }

    /// A todo plan sent in an earlier turn is kept in place as an optional
    /// `Continuation` fragment of that turn's group. Evicting it alone split
    /// the group, so every later request of the session was refused.
    #[test]
    fn a_note_kept_inside_an_older_turn_does_not_split_its_group() {
        let sizer = CharRatioSizer::default();
        let older = ConversationGroupId::new("turn:0");
        let mut note = ContextFragment::new(
            "sent-note:1:0000",
            FragmentKind::Continuation,
            FragmentSource::Host,
            RegistryRevision::new("n0"),
            FragmentContent::Text("<todo_plan>unfinished</todo_plan>".to_owned()),
        )
        .optional()
        .in_conversation_group(older.clone());
        note.position =
            crate::fragment::ContextPosition::new(crate::fragment::ContextLane::Conversation, 0);
        let mut fragments = vec![required_system("sys", "ok"), note];
        for index in 0..4u64 {
            let mut message = history_fragment(
                &format!("history:{index}"),
                index as i32,
                &format!("{index}{}", "x".repeat(400)),
            );
            message.conversation_group = Some(older.clone());
            fragments.push(message);
        }

        let total = total_input_tokens(&fragments, &sizer);
        let evicted = |budget: u32| {
            let profile = test_profile(budget + 50, budget + 50, 50);
            let context = ContextPolicy::new(RegistryRevision::new("policy-1"), 50, 0);
            let compaction = CompactionPolicy::new(RegistryRevision::new("cp-1"), budget, budget);
            let compactor = StructuralCompactor::new(compaction);
            ContextPlanner::new(&profile, &sizer, context)
                .with_compactor(&compactor)
                .plan(fragments.clone())
                .expect("the group is kept or removed whole")
                .compaction_outcome()
                .evicted
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        // Slightly over budget, the note was the first thing to go; well over,
        // the whole turn goes. Either way the group is never split.
        for budget in [total - 1, 60] {
            let evicted = evicted(budget);
            let note = evicted.iter().any(|id| id == "sent-note:1:0000");
            let messages = evicted
                .iter()
                .filter(|id| id.starts_with("history:"))
                .count();
            assert_eq!(messages, if note { 4 } else { 0 }, "{budget}: {evicted:?}");
        }
        assert!(!evicted(60).is_empty());
    }

    /// A bounded fragment, an evicted fragment, and an untouched fragment, with
    /// the uncompacted originals they came from.
    fn memo_fixture() -> (Vec<ContextFragment>, Vec<ContextFragment>) {
        let original = vec![
            required_system("sys", "be helpful"),
            history_fragment("history:0", 0, &"a".repeat(2_000)),
            memory_fragment("memory:0", "stale note"),
            history_fragment("history:1", 1, "short"),
        ];
        let mut bounded = original[1].clone();
        bounded.content = FragmentContent::Text("a".repeat(200));
        let compacted = vec![original[0].clone(), bounded, original[3].clone()];
        (original, compacted)
    }

    /// Requirement "Compaction decisions replay across requests".
    #[test]
    fn a_memo_replays_identical_bounded_content_and_evictions() {
        let (original, compacted) = memo_fixture();
        let memo = CompactionMemo::record(&original, &compacted);
        assert_eq!(memo.len(), 2);

        // The next request carries the same fragments plus a new one.
        let mut next = original.clone();
        next.push(history_fragment("history:2", 2, "new exchange"));
        let (replayed, outcome) = memo.replay(&next).expect("decisions apply");

        let mut expected = compacted.clone();
        expected.push(next[4].clone());
        assert_eq!(replayed, expected);
        assert_eq!(outcome.bounded, vec![FragmentId::new("history:0")]);
        assert_eq!(outcome.evicted, vec![FragmentId::new("memory:0")]);
    }

    #[test]
    fn a_memo_ignores_changed_content_and_required_fragments() {
        let (original, compacted) = memo_fixture();
        let memo = CompactionMemo::record(&original, &compacted);

        let mut changed = original.clone();
        changed[1].content = FragmentContent::Text("b".repeat(2_000));
        changed[2] = ContextFragment::new(
            "memory:0",
            FragmentKind::Memory,
            FragmentSource::Host,
            RegistryRevision::from_content("stale note"),
            FragmentContent::Text("stale note".to_owned()),
        );
        assert!(
            memo.replay(&changed).is_none(),
            "neither changed content nor a now-required fragment is replayed"
        );
    }

    #[test]
    fn a_memo_that_would_split_a_conversation_group_does_not_replay() {
        let group = ConversationGroupId::new("turn:0");
        let mut first = history_fragment("history:0", 0, "first");
        first.conversation_group = Some(group.clone());
        let mut second = history_fragment("history:1", 1, "second");
        second.conversation_group = Some(group);
        let original = vec![required_system("sys", "be helpful"), first, second];
        let memo = CompactionMemo::record(&original, &original[..1]);

        // One member changed since the group was evicted, so only the other
        // would be dropped. That splits the group, so nothing replays.
        let mut next = original.clone();
        next[2].content = FragmentContent::Text("edited".to_owned());
        assert!(memo.replay(&next).is_none());
        assert!(memo.replay(&original).is_some());
    }
}
