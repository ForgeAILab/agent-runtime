//! The run-scoped planning context: the one place a turn becomes a request.
//!
//! Everything the direct loop needs in order to build a provider request is
//! frozen here at session start — the resolved model profile, the request
//! sizer, the context and compaction policies, the provider's declared cache
//! capability, and the registry/activation revisions that belong in a plan's
//! fingerprint. A turn then hands its fragments to [`RunPlanner::plan_turn`]
//! and gets back an immutable [`ContextPlan`].
//!
//! Freezing matters as much as planning does. A control-plane refresh, a
//! plugin install, or a background catalog update must not change what an
//! in-flight request is sending, so a `RunPlanner` holds its own profile and
//! revisions and never consults a mutable source mid-turn.
//!
//! The one deliberate absence is a fallback. There is no "assume a reasonable
//! context window" path: a runtime built without a resolvable model profile
//! fails at build time, because guessing a window is exactly how uncounted
//! context reaches a provider.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use agent_runtime_context::budget::{BudgetReport, ContextBudget, ContextError, ContextPolicy};
use agent_runtime_context::cache::{CachePlan, ProviderCacheCapability};
use agent_runtime_context::compaction::{
    CompactionError, CompactionMemo, CompactionOutcome, CompactionResult,
    LosslessSummaryProducer as ContextLosslessSummaryProducer, LosslessSummaryProvenance,
    StructuralCompactor, SummaryProvenance,
};
use agent_runtime_context::fragment::{
    CacheClass, ContextFragment, ContextLane, ContextPosition, ConversationGroupId,
    FragmentContent, FragmentId, FragmentKind, FragmentSource, Requirement, Sensitivity,
    ToolExchange,
};
use agent_runtime_context::plan::{ContextPlan, PlanInputs};
use agent_runtime_context::planner::{Compactor, ContextPlanner};
use agent_runtime_context::sizing::{EstimationConfidence, RequestSizer};
use agent_runtime_core::catalog::ComponentRef;
use agent_runtime_core::catalog::ResolvedModelProfile;
use agent_runtime_core::content::{
    ContentPart, Message, REGISTRY_CALL, ReasoningProducer, Role, UnsignedReasoning,
};
use agent_runtime_core::ids::ToolCallId;
use agent_runtime_core::manifest::{
    ActivatedCapability, CapabilityResolution, ContextSegmentRecord, LosslessSummaryClassification,
    LosslessSummaryProducer, LosslessSummaryRecord, ModelResolution, PolicyRevisions, RunManifest,
    SegmentId, SegmentSensitivity, SummaryCoverage,
};
use agent_runtime_core::provider::{
    CacheEndpointIdentity, HostedTool, ProviderRequest, ToolSchema, TrailingSystemPlacement,
};
use agent_runtime_core::store::VersionedSessionState;
use agent_runtime_registry::{Fingerprint, RegistryRevision};
use serde::{Deserialize, Serialize};

/// The `PlanInputs` key carrying the sealed registry snapshot's fingerprint.
pub const REGISTRY_SNAPSHOT_KEY: &str = "registry_snapshot";
/// The `PlanInputs` key carrying the scoped view's fingerprint.
pub const SCOPED_VIEW_KEY: &str = "scoped_view";
/// The `PlanInputs` key carrying the active activation epoch's fingerprint.
pub const ACTIVATION_KEY: &str = "activation";
/// The ordered harness pipeline fingerprint.
pub const HARNESS_PIPELINE_KEY: &str = "harness_pipeline";
/// The `PlanInputs` key carrying the compaction policy's revision.
pub const COMPACTION_POLICY_KEY: &str = "compaction_policy";
/// The `PlanInputs` key carrying the provider cache capability's revision.
pub const CACHE_POLICY_KEY: &str = "cache_policy";
/// Protected session namespace carrying the prior cache-plan comparison
/// baseline across process resume.
pub(crate) const PREVIOUS_CACHE_STATE_NAMESPACE: &str = "runtime.core.previous_cache";
const PREVIOUS_CACHE_STATE_REVISION: &str = "previous-cache-state-1";
pub(crate) const SENT_NOTES_STATE_NAMESPACE: &str = "runtime.core.sent_notes";
const SENT_NOTES_STATE_REVISION: &str = "sent-notes-state-1";
/// Id prefix of a sent note rendered back into the conversation.
const SENT_NOTE_ID_PREFIX: &str = "sent-note";
/// Number of most-recent completed intra-turn tool exchanges kept
/// `Requirement::Required` while an active turn is still in flight.
const RECENT_INTRA_TURN_EXCHANGES_TO_KEEP_REQUIRED: usize = 2;
/// Smallest reported and estimated input, in tokens, that may calibrate the
/// sizer. Smaller requests are dominated by framing and give a noisy ratio.
const MIN_CALIBRATION_TOKENS: u64 = 4_096;
/// Headroom applied on top of the measured ratio, in parts per million, so a
/// calibrated estimate stays slightly above the provider's count.
const CALIBRATION_MARGIN_PPM: u64 = 1_050_000;
/// Bounds on the calibration scale, in parts per million.
const MIN_CALIBRATION_SCALE_PPM: u64 = 250_000;
const MAX_CALIBRATION_SCALE_PPM: u64 = 2_000_000;

/// Result of validating a persisted cache baseline against this planner.
///
/// Cache state is an optimization, not canonical conversation state. A valid
/// record from another model profile or provider cache contract is therefore
/// rebased safely, while malformed or unknown-schema records still fail
/// closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreviousCacheRestore {
    /// The prior cache plan is compatible and was restored.
    Restored,
    /// The record is valid but incompatible and must be discarded.
    Rebased,
}

/// The run-scoped revisions folded into every plan fingerprint this session
/// produces.
#[derive(Debug, Clone)]
pub struct RunRevisions {
    /// The sealed registry snapshot's fingerprint.
    pub registry_snapshot: Fingerprint,
    /// The scoped view's fingerprint.
    pub scoped_view: Fingerprint,
    /// The active activation epoch's fingerprint.
    pub activation: Fingerprint,
    /// The ordered harness pipeline's fingerprint.
    pub harness_pipeline: Fingerprint,
}

impl RunRevisions {
    /// Revisions for a session with no registry composed: all three anchors
    /// are the fingerprint of the empty set, which is stable and comparable
    /// rather than absent.
    pub fn empty() -> Self {
        let empty = Fingerprint::of_fields(["empty"]);
        Self {
            registry_snapshot: empty.clone(),
            scoped_view: empty.clone(),
            activation: empty.clone(),
            harness_pipeline: empty,
        }
    }
}

/// Omits every fragment whose carrier is in `fragments` with the content it
/// names, and pins that carrier for this plan so neither replay nor
/// compaction can bound or evict it. A carried fragment whose carrier is
/// missing or changed stays in the plan.
fn apply_carriers(fragments: &mut Vec<ContextFragment>) {
    let wanted: BTreeSet<&FragmentId> = fragments
        .iter()
        .filter_map(|fragment| fragment.carried_by.as_ref())
        .map(|carrier| &carrier.fragment)
        .collect();
    if wanted.is_empty() {
        return;
    }
    let present: BTreeMap<FragmentId, Fingerprint> = fragments
        .iter()
        .filter(|fragment| wanted.contains(&fragment.id))
        .map(|fragment| (fragment.id.clone(), fragment.content.fingerprint()))
        .collect();
    let mut pinned = BTreeSet::new();
    fragments.retain(|fragment| {
        let Some(carrier) = &fragment.carried_by else {
            return true;
        };
        let carried = present.get(&carrier.fragment) == Some(&carrier.content);
        if carried {
            pinned.insert(carrier.fragment.clone());
        }
        !carried
    });
    for fragment in fragments.iter_mut() {
        if pinned.contains(&fragment.id) {
            fragment.requirement = Requirement::Required;
        }
    }
}

/// The sizer's measured error against provider-reported input.
///
/// The scale is the ratio of reported input to the raw estimate of the last
/// observed request. It applies only to fragments that were in that request,
/// up to the raw size each had then: they are almost all of the next request,
/// so the ratio fits them, while new content and growth keep the raw estimate
/// instead of inheriting a ratio measured on a different mix of history, tool
/// results, and reasoning. Fragments are matched by id, so an edit that
/// shrinks one (compaction stripping a reasoning summary, say) always lowers
/// its estimate.
#[derive(Debug, Default)]
struct InputCalibration {
    /// Parts per million applied to observed fragments; zero when uncalibrated.
    scale_ppm: u32,
    /// Raw size of each fragment in the request the scale was measured on.
    observed: std::sync::Arc<BTreeMap<FragmentId, u32>>,
    /// The committed request whose provider usage has not been observed yet.
    awaiting: Option<CalibrationSample>,
}

#[derive(Debug, Clone)]
struct CalibrationSample {
    raw_tokens: u64,
    fragments: std::sync::Arc<BTreeMap<FragmentId, u32>>,
}

/// State produced by one plan that takes effect only if that plan crosses the
/// provider boundary.
#[derive(Debug)]
struct StagedPlanState {
    plan: Fingerprint,
    memo: std::sync::Arc<CompactionMemo>,
    sample: CalibrationSample,
    notes: Option<SentNotes>,
}

/// One note as it closed a request. Only `Public` notes are kept, so the
/// record is safe for any session store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SentNote {
    /// The contributing fragment's id.
    id: FragmentId,
    kind: FragmentKind,
    content: FragmentContent,
}

/// The notes that closed one request, kept before the response to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SentNotes {
    /// Absolute history index the response took: the history length when
    /// the request was sent.
    position: usize,
    /// Fingerprint of that response, once history holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response: Option<Fingerprint>,
    notes: Vec<SentNote>,
}

/// Closing notes already sent, kept where the model read them.
///
/// A note re-contributed on every request would otherwise move to the new
/// end and leave a gap where the model read it, which rewrites the cached
/// prefix and invalidates every thinking block produced after it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct SentNoteLedger {
    /// Notes whose response history holds, in history order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    entries: Vec<SentNotes>,
    /// Notes of the last request that crossed the provider boundary, until
    /// history holds its response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<SentNotes>,
}

impl SentNoteLedger {
    fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.pending.is_none()
    }

    /// Settles the pending notes against `history` (absolute indices start
    /// at `offset`) and drops entries whose response is gone or changed.
    fn settle(&mut self, history: &[Message], offset: usize) {
        let end = offset.saturating_add(history.len());
        let at = |position: usize| {
            position
                .checked_sub(offset)
                .and_then(|index| history.get(index))
        };
        if let Some(mut pending) = self.pending.take() {
            if pending.position >= end {
                // The same request again (a retry); its response is not in.
                self.pending = Some(pending);
            } else if let Some(message) = at(pending.position)
                && message.role == Role::Assistant
            {
                pending.response = Some(response_fingerprint(message));
                self.entries
                    .retain(|entry| entry.position != pending.position);
                self.entries.push(pending);
                self.entries.sort_by_key(|entry| entry.position);
            }
        }
        self.entries.retain(|entry| {
            entry.position < end
                && at(entry.position).is_none_or(|message| {
                    entry.response.as_ref() == Some(&response_fingerprint(message))
                })
        });
    }
}

fn response_fingerprint(message: &Message) -> Fingerprint {
    Fingerprint::of(serde_json::to_vec(message).expect("messages are JSON serializable"))
}

/// Scales the inner sizer's count for fragments observed in the calibration
/// request. Identity and confidence are the inner sizer's, so calibration
/// never changes a plan fingerprint.
#[derive(Debug)]
struct CalibratedSizer<'a> {
    inner: &'a dyn RequestSizer,
    scale_ppm: u32,
    observed: &'a BTreeMap<FragmentId, u32>,
}

impl CalibratedSizer<'_> {
    fn scale(&self, tokens: u32) -> u32 {
        let scaled = (u64::from(tokens) * u64::from(self.scale_ppm)).div_ceil(1_000_000);
        u32::try_from(scaled).unwrap_or(u32::MAX)
    }
}

impl RequestSizer for CalibratedSizer<'_> {
    fn size_fragment(&self, fragment: &ContextFragment) -> u32 {
        let tokens = self.inner.size_fragment(fragment);
        let Some(&observed) = self.observed.get(&fragment.id) else {
            return tokens;
        };
        if self.scale_ppm == 0 {
            return tokens;
        }
        let measured = tokens.min(observed);
        self.scale(measured).saturating_add(tokens - measured)
    }

    fn size_message(&self, message: &Message) -> u32 {
        self.inner.size_message(message)
    }

    fn size_tool_schema(&self, schema: &ToolSchema) -> u32 {
        self.inner.size_tool_schema(schema)
    }

    fn revision(&self) -> ComponentRef {
        self.inner.revision()
    }

    fn confidence(&self) -> EstimationConfidence {
        self.inner.confidence()
    }
}

/// Records the fragment set a compactor returned, so the planner can derive
/// the decisions to replay on the next request.
#[derive(Debug)]
struct CapturingCompactor<'a> {
    inner: &'a StructuralCompactor,
    output: Mutex<Option<Vec<ContextFragment>>>,
}

impl CapturingCompactor<'_> {
    fn capture(&self, result: &Option<CompactionResult>) {
        if let Some(result) = result {
            *self
                .output
                .lock()
                .expect("compaction capture lock poisoned") = Some(result.fragments.clone());
        }
    }

    fn into_output(self) -> Option<Vec<ContextFragment>> {
        self.output
            .into_inner()
            .expect("compaction capture lock poisoned")
    }
}

impl Compactor for CapturingCompactor<'_> {
    fn compact(
        &self,
        fragments: &[ContextFragment],
        report: &BudgetReport,
        budget: &ContextBudget,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        let result = self.inner.compact(fragments, report, budget)?;
        self.capture(&result);
        Ok(result)
    }

    fn compact_with_sizer(
        &self,
        fragments: &[ContextFragment],
        report: &BudgetReport,
        budget: &ContextBudget,
        sizer: &dyn RequestSizer,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        let result = self
            .inner
            .compact_with_sizer(fragments, report, budget, sizer)?;
        self.capture(&result);
        Ok(result)
    }
}

#[derive(Debug)]
struct CommittedCachePlan {
    plan: CachePlan,
    persisted: std::sync::OnceLock<std::sync::Arc<VersionedSessionState>>,
}

/// A frozen, run-scoped planner. One per session.
#[derive(Debug)]
pub struct RunPlanner {
    profile: ResolvedModelProfile,
    provider_name: String,
    requires_nonempty_assistant_content: bool,
    replays_prior_reasoning: bool,
    sizer: std::sync::Arc<dyn RequestSizer>,
    policy: ContextPolicy,
    compactor: Option<StructuralCompactor>,
    cache_capability: ProviderCacheCapability,
    revisions: RunRevisions,
    cache_endpoint_identity: Option<CacheEndpointIdentity>,
    cache_session_partition: Option<Fingerprint>,
    hosted_tools: Option<Fingerprint>,
    /// The last provider-committed request's cache plan, also restored on resume.
    /// Turns run serially but share the planner.
    previous_cache: Mutex<Option<std::sync::Arc<CommittedCachePlan>>>,
    input_cap: Option<u32>,
    /// The exact immutable plan that crossed the provider-start boundary for
    /// the latest request, retained for diagnostics and Runtime-owned maintenance.
    /// Callers cannot replace its identity or prompt contents.
    last_plan: Mutex<Option<ContextPlan>>,
    /// Compaction decisions behind the last provider-committed plan.
    compaction_memo: Mutex<std::sync::Arc<CompactionMemo>>,
    /// The sizer's measured error against provider-reported input.
    calibration: Mutex<InputCalibration>,
    /// Memo and calibration sample of the latest plan, applied on commit.
    staged: Mutex<Option<StagedPlanState>>,
    /// Closing notes already sent, kept where they were sent.
    sent_notes: Mutex<SentNoteLedger>,
}

/// What one planned turn produced.
#[derive(Debug)]
pub struct PlannedTurn {
    /// The immutable plan every provider request for this turn derives from.
    pub plan: ContextPlan,
    /// The audit manifest for this turn.
    pub manifest: RunManifest,
}

impl RunPlanner {
    /// Freezes a planner for one session.
    pub fn new(
        profile: ResolvedModelProfile,
        provider_name: impl Into<String>,
        sizer: std::sync::Arc<dyn RequestSizer>,
        policy: ContextPolicy,
        compactor: Option<StructuralCompactor>,
        cache_capability: ProviderCacheCapability,
        revisions: RunRevisions,
    ) -> Self {
        Self {
            profile,
            provider_name: provider_name.into(),
            requires_nonempty_assistant_content: false,
            replays_prior_reasoning: false,
            sizer,
            policy,
            compactor,
            cache_capability,
            revisions,
            cache_endpoint_identity: None,
            cache_session_partition: None,
            hosted_tools: None,
            previous_cache: Mutex::new(None),
            input_cap: None,
            last_plan: Mutex::new(None),
            compaction_memo: Mutex::new(std::sync::Arc::default()),
            calibration: Mutex::new(InputCalibration::default()),
            staged: Mutex::new(None),
            sent_notes: Mutex::new(SentNoteLedger::default()),
        }
    }

    /// Caps provider input at a host working-set ceiling.
    pub fn with_input_cap(mut self, hard_tokens: u32) -> Self {
        self.input_cap = Some(hard_tokens);
        self
    }

    /// The frozen model profile this session plans against.
    pub fn profile(&self) -> &ResolvedModelProfile {
        &self.profile
    }

    /// Admits a temporary correction against the same frozen input limits and
    /// wire sizer as the original request, without rewriting its context plan.
    pub(crate) fn correction_budget(&self, request: &ProviderRequest) -> (u32, u32) {
        let budget = ContextBudget::from_limits(&self.profile.limits, &self.policy);
        let input_budget = self
            .input_cap
            .map_or(budget.input_budget, |cap| cap.min(budget.input_budget));
        let tokens = request
            .messages
            .iter()
            .map(|message| self.sizer.size_message(message))
            .chain(
                request
                    .tools
                    .iter()
                    .map(|tool| self.sizer.size_tool_schema(tool)),
            )
            .fold(0u32, u32::saturating_add);
        (tokens, input_budget)
    }

    pub(crate) fn reasoning_producer(&self) -> ReasoningProducer {
        ReasoningProducer {
            provider: self.provider_name.clone(),
            model: self.profile.model.clone(),
        }
    }

    pub(crate) fn with_prior_reasoning(mut self, required: bool) -> Self {
        self.replays_prior_reasoning = required;
        self
    }

    pub(crate) fn with_nonempty_assistant_content(mut self, required: bool) -> Self {
        self.requires_nonempty_assistant_content = required;
        self
    }

    pub(crate) fn with_hosted_tools(mut self, tools: &[HostedTool]) -> Self {
        // Preserve existing identities when no hosted tools are enabled.
        self.hosted_tools = (!tools.is_empty()).then(|| {
            Fingerprint::of(serde_json::to_vec(tools).expect("hosted tools are JSON serializable"))
        });
        self
    }

    /// The run-scoped revisions folded into every plan fingerprint.
    pub fn revisions(&self) -> &RunRevisions {
        &self.revisions
    }

    /// Uses a host-supplied opaque endpoint/partition identity for every
    /// cache plan this run produces. The endpoint itself never enters a
    /// request or event; only its digest/revision are folded into identity.
    pub fn with_cache_endpoint_identity(mut self, identity: CacheEndpointIdentity) -> Self {
        self.cache_endpoint_identity = Some(identity);
        self
    }

    /// Creates an independent planner for one session.
    ///
    /// Immutable profile/policy inputs are cloned; mutable cache history
    /// always starts empty and can never be observed by another session.
    pub fn fork_session(&self, session: &agent_runtime_core::ids::SessionId) -> Self {
        let mut planner = Self::new(
            self.profile.clone(),
            self.provider_name.clone(),
            self.sizer.clone(),
            self.policy.clone(),
            self.compactor.clone(),
            self.cache_capability.clone(),
            self.revisions.clone(),
        )
        .with_nonempty_assistant_content(self.requires_nonempty_assistant_content)
        .with_prior_reasoning(self.replays_prior_reasoning);
        planner.hosted_tools = self.hosted_tools.clone();
        if let Some(endpoint) = &self.cache_endpoint_identity {
            planner = planner.with_cache_endpoint_identity(endpoint.clone());
        }
        planner.input_cap = self.input_cap;
        planner.cache_session_partition =
            Some(Fingerprint::of_fields(["session", session.as_str()]));
        planner
    }

    pub(crate) fn restore_previous_cache(
        &self,
        persisted: &VersionedSessionState,
    ) -> Result<PreviousCacheRestore, String> {
        let expected_revision = RegistryRevision::new(PREVIOUS_CACHE_STATE_REVISION);
        if persisted.revision != expected_revision {
            return Err(format!(
                "previous cache state revision `{}` is incompatible with `{expected_revision}`",
                persisted.revision
            ));
        }
        let cache: CachePlan = serde_json::from_value(persisted.value.clone())
            .map_err(|error| format!("previous cache state is malformed: {error}"))?;
        if cache.identity != self.profile.fingerprint() {
            return Ok(PreviousCacheRestore::Rebased);
        }
        if cache.provider_cache.capability != self.cache_capability {
            return Ok(PreviousCacheRestore::Rebased);
        }
        *self
            .previous_cache
            .lock()
            .expect("cache plan lock poisoned") = Some(std::sync::Arc::new(CommittedCachePlan {
            plan: cache,
            persisted: Default::default(),
        }));
        Ok(PreviousCacheRestore::Restored)
    }

    pub(crate) fn persisted_previous_cache(&self) -> Option<VersionedSessionState> {
        #[cfg(feature = "test-support")]
        let _profile =
            agent_runtime_core::journal::profile::enter_sync("rt.runtime.persisted_previous_cache");
        self.persisted_previous_cache_shared()
            .map(|value| value.as_ref().clone())
    }
    pub(crate) fn persisted_previous_cache_shared(
        &self,
    ) -> Option<std::sync::Arc<VersionedSessionState>> {
        #[cfg(feature = "test-support")]
        let _profile =
            agent_runtime_core::journal::profile::enter_sync("rt.runtime.previous_cache_shared");
        let cache = self
            .previous_cache
            .lock()
            .expect("cache plan lock poisoned")
            .clone()?;
        Some(
            cache
                .persisted
                .get_or_init(|| {
                    #[cfg(feature = "test-support")]
                    agent_runtime_core::journal::profile::event(
                        "rt.work.previous_cache_serializations",
                        1,
                        0,
                    );
                    let value =
                        serde_json::to_value(&cache.plan).expect("cache plan is JSON serializable");
                    std::sync::Arc::new(
                        VersionedSessionState::new(
                            RegistryRevision::new(PREVIOUS_CACHE_STATE_REVISION),
                            value,
                        )
                        .redaction_safe(),
                    )
                })
                .clone(),
        )
    }
    /// The sent-note ledger as session state, or `None` while it is empty.
    ///
    /// It holds only `Public` notes, so it is redaction-safe: a host whose
    /// ordinary store keeps no sensitive state still hands it back on resume.
    /// Losing it would cost a cache rewrite from the earliest kept note.
    pub(crate) fn persisted_sent_notes(&self) -> Option<VersionedSessionState> {
        let ledger = self.sent_notes.lock().expect("sent notes lock poisoned");
        (!ledger.is_empty()).then(|| {
            VersionedSessionState::new(
                RegistryRevision::new(SENT_NOTES_STATE_REVISION),
                serde_json::to_value(&*ledger).expect("sent notes are JSON serializable"),
            )
            .redaction_safe()
        })
    }

    /// Restores the sent-note ledger. Returns `false`, leaving the ledger
    /// empty, for a record this runtime cannot read: losing it costs one
    /// cache rewrite, not the session.
    pub(crate) fn restore_sent_notes(&self, persisted: &VersionedSessionState) -> bool {
        if persisted.revision != RegistryRevision::new(SENT_NOTES_STATE_REVISION) {
            return false;
        }
        match serde_json::from_value::<SentNoteLedger>(persisted.value.clone()) {
            Ok(ledger) => {
                *self.sent_notes.lock().expect("sent notes lock poisoned") = ledger;
                true
            }
            Err(_) => false,
        }
    }

    fn notes_in_place(&self) -> bool {
        self.cache_capability.contract.trailing_system == TrailingSystemPlacement::InPlace
    }

    /// Renders every settled note before its response and carries a closing
    /// note whose text equals its latest rendered copy.
    fn place_sent_notes(
        &self,
        fragments: &mut Vec<ContextFragment>,
        history: &[Message],
        history_index_offset: usize,
    ) {
        let entries = {
            let mut ledger = self.sent_notes.lock().expect("sent notes lock poisoned");
            ledger.settle(history, history_index_offset);
            ledger.entries.clone()
        };
        let mut latest: BTreeMap<FragmentId, (FragmentId, Fingerprint)> = BTreeMap::new();
        let mut placed = Vec::new();
        // A pinned internal instruction shares its first response's
        // sequence. Public notes still belong *after* the instruction.
        let pinned = fragments
            .iter()
            .find(|fragment| {
                fragment.position.lane == ContextLane::Conversation
                    && fragment.kind == FragmentKind::Continuation
            })
            .map(|fragment| fragment.position);
        for entry in entries {
            // The note follows the message before its response; both must be
            // in this view.
            if entry.position <= history_index_offset {
                continue;
            }
            let response_id = FragmentId::new(format!("history:{}", entry.position));
            let Some(response) = fragments.iter().find(|fragment| fragment.id == response_id)
            else {
                continue;
            };
            let (group, class, requirement) = (
                response.conversation_group.clone(),
                response.cache_class,
                response.requirement,
            );
            let (sequence, priority) = if pinned == Some(response.position) {
                (entry.position, -1)
            } else {
                (entry.position - 1, entry.position as i32)
            };
            for (index, note) in entry.notes.iter().enumerate() {
                let id = format!("{SENT_NOTE_ID_PREFIX}:{}:{index:04}", entry.position);
                let mut fragment = ContextFragment::new(
                    id.clone(),
                    note.kind,
                    FragmentSource::Host,
                    RegistryRevision::from_content(
                        serde_json::to_vec(&note.content)
                            .expect("note content is JSON serializable"),
                    ),
                    note.content.clone(),
                )
                .with_position(ContextPosition::new(
                    ContextLane::Conversation,
                    sequence as u64,
                ))
                .with_priority(priority)
                .with_cache_class(class)
                .with_sensitivity(Sensitivity::Public);
                if let Some(group) = &group {
                    fragment = fragment.in_conversation_group(group.clone());
                }
                if requirement == Requirement::Optional {
                    fragment = fragment.optional();
                }
                latest.insert(
                    note.id.clone(),
                    (FragmentId::new(id), note.content.fingerprint()),
                );
                placed.push(fragment);
            }
        }
        for fragment in fragments.iter_mut() {
            if fragment.position.lane != ContextLane::TailContext {
                continue;
            }
            if let Some((copy, content)) = latest.get(&fragment.id)
                && *content == fragment.content.fingerprint()
            {
                fragment.carried_by = Some(agent_runtime_context::fragment::Carrier {
                    fragment: copy.clone(),
                    content: content.clone(),
                });
            }
        }
        fragments.extend(placed);
    }

    pub(crate) fn has_previous_cache(&self) -> bool {
        self.previous_cache
            .lock()
            .expect("cache plan lock poisoned")
            .is_some()
    }

    pub(crate) fn request_divergence(
        &self,
        plan: &ContextPlan,
    ) -> Option<agent_runtime_core::event::RequestDivergence> {
        let previous = self
            .previous_cache
            .lock()
            .expect("cache plan lock poisoned")
            .clone()?;
        let mut report = agent_runtime_context::cache::request_divergence(
            &previous.plan.segments,
            plan.segments(),
        );
        if let Some(previous_plan) = self
            .last_plan
            .lock()
            .expect("last plan lock poisoned")
            .as_ref()
        {
            report.previous_fragment_kind = previous_plan
                .segments()
                .get(report.shared_prefix_segments)
                .map(|s| s.kind.as_str().to_owned());
        }
        Some(report)
    }

    /// Commits a cache plan only once its corresponding provider request has
    /// crossed the preflight boundary. Planning alone must not establish a
    /// predecessor: validation, cancellation, and other pre-I/O failures do
    /// not represent a provider request that could seed the next comparison.
    pub(crate) fn commit_cache_plan(&self, cache_plan: &CachePlan) {
        *self
            .previous_cache
            .lock()
            .expect("cache plan lock poisoned") = Some(std::sync::Arc::new(CommittedCachePlan {
            plan: cache_plan.clone(),
            persisted: Default::default(),
        }));
    }

    /// Commits the exact plan that crossed the provider-start boundary and
    /// seeds both predecessor comparison and the session-bound maintenance
    /// seam.
    pub(crate) fn commit_provider_plan(&self, plan: &ContextPlan) {
        if let Some(cache_plan) = plan.cache_plan() {
            self.commit_cache_plan(cache_plan);
        }
        *self.last_plan.lock().expect("last plan lock poisoned") = Some(plan.clone());
        let staged = self
            .staged
            .lock()
            .expect("staged plan lock poisoned")
            .take();
        if let Some(staged) = staged.filter(|staged| staged.plan == plan.fingerprint()) {
            *self
                .compaction_memo
                .lock()
                .expect("compaction memo lock poisoned") = staged.memo;
            // Whatever an earlier request left pending was settled when this
            // plan was built; only this request's notes can await a response.
            self.sent_notes
                .lock()
                .expect("sent notes lock poisoned")
                .pending = staged.notes;
            self.calibration
                .lock()
                .expect("calibration lock poisoned")
                .awaiting = Some(staged.sample);
        }
    }

    /// Calibrates the sizer from the provider's input count for the last
    /// committed request. The caller reports only an attempt whose request
    /// matched its plan; the first such report per commit is used.
    pub(crate) fn observe_provider_input(&self, reported_input: u64) {
        let mut calibration = self.calibration.lock().expect("calibration lock poisoned");
        let Some(sample) = calibration.awaiting.take() else {
            return;
        };
        if reported_input < MIN_CALIBRATION_TOKENS || sample.raw_tokens < MIN_CALIBRATION_TOKENS {
            return;
        }
        let scale = (u128::from(reported_input) * u128::from(CALIBRATION_MARGIN_PPM))
            / u128::from(sample.raw_tokens);
        let scale = u64::try_from(scale)
            .unwrap_or(MAX_CALIBRATION_SCALE_PPM)
            .clamp(MIN_CALIBRATION_SCALE_PPM, MAX_CALIBRATION_SCALE_PPM);
        calibration.scale_ppm = u32::try_from(scale).unwrap_or(u32::MAX);
        calibration.observed = sample.fragments;
    }

    /// Retires the provider-cache predecessor and maintenance seam after a
    /// permissive capability downgrade changes the request's tool prefix.
    /// Keeping either value would let a later turn or cache operation address
    /// a plan whose provider-visible schemas no longer match the committed
    /// request.
    pub(crate) fn retire_cache_baseline(&self) {
        *self
            .previous_cache
            .lock()
            .expect("cache plan lock poisoned") = None;
        *self.last_plan.lock().expect("last plan lock poisoned") = None;
    }

    /// Returns a clone of the last provider-committed immutable plan. The
    /// caller receives no mutable access and must still pass all cache
    /// conformance/authority/budget checks when constructing an operation.
    pub(crate) fn last_planned_input_tokens(&self) -> Option<u64> {
        self.last_plan
            .lock()
            .expect("last plan lock poisoned")
            .as_ref()
            .map(|plan| u64::from(plan.input_tokens()))
    }

    pub(crate) fn last_committed_plan(&self) -> Option<ContextPlan> {
        self.last_plan
            .lock()
            .expect("last plan lock poisoned")
            .clone()
    }

    /// Builds the fragments for one turn and compiles them into a plan.
    ///
    /// The fragment set is the complete request: host instructions, the
    /// activated tool schemas, and the conversation history. Nothing else may
    /// reach the provider, which is what makes the plan's token accounting
    /// authoritative rather than advisory.
    pub fn plan_turn(
        &self,
        system_prompt: Option<&str>,
        history: &[Message],
        tools: &[ToolSchema],
    ) -> Result<PlannedTurn, ContextError> {
        // Treat the newest user message as the active continuation. Live
        // Runtime turns use the explicit `*_from` methods with a host-owned
        // start index, while this convenience helper preserves ordinary
        // prior-turn grouping for callers supplying complete history.
        let active_turn_start = history
            .iter()
            .rposition(|message| message.role == Role::User);
        self.plan_turn_with_start(
            system_prompt,
            history,
            tools,
            &[],
            active_turn_start,
            0,
            &[],
            &self.revisions,
            &[],
        )
    }

    /// Plans a live activated request with direct harness contributions and
    /// the exact revisions frozen for this provider boundary.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_activated_turn_from(
        &self,
        system_prompt: Option<&str>,
        history: &[Message],
        tools: &[ToolSchema],
        contributed: &[ContextFragment],
        active_turn_start: usize,
        revisions: &RunRevisions,
        activation: &[ActivatedCapability],
    ) -> Result<PlannedTurn, ContextError> {
        if active_turn_start >= history.len() {
            return Err(ContextError::compaction(format!(
                "active turn history start {active_turn_start} is outside history length {}",
                history.len()
            )));
        }
        self.plan_turn_with_start(
            system_prompt,
            history,
            tools,
            contributed,
            Some(active_turn_start),
            0,
            &[],
            revisions,
            activation,
        )
    }

    /// Plans an attributed internal turn whose required instruction is a
    /// contributed tail fragment rather than a canonical user-history item.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_internal_turn_from(
        &self,
        system_prompt: Option<&str>,
        history: &[Message],
        history_index_offset: usize,
        tools: &[ToolSchema],
        contributed: &[ContextFragment],
        active_suffix_start: Option<usize>,
        semantic_provenance: &[SummaryProvenance],
        revisions: &RunRevisions,
        activation: &[ActivatedCapability],
    ) -> Result<PlannedTurn, ContextError> {
        if active_suffix_start.is_some_and(|start| start >= history.len()) {
            return Err(ContextError::compaction(format!(
                "internal active suffix start {:?} is outside history length {}",
                active_suffix_start,
                history.len()
            )));
        }
        self.plan_turn_with_start(
            system_prompt,
            history,
            tools,
            contributed,
            active_suffix_start,
            history_index_offset,
            semantic_provenance,
            revisions,
            activation,
        )
    }

    /// Plans a history view whose complete old prefix was replaced by
    /// checkpointed semantic summaries.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_projected_turn_from(
        &self,
        system_prompt: Option<&str>,
        history: &[Message],
        history_index_offset: usize,
        tools: &[ToolSchema],
        contributed: &[ContextFragment],
        active_turn_start: usize,
        semantic_provenance: &[SummaryProvenance],
        revisions: &RunRevisions,
        activation: &[ActivatedCapability],
    ) -> Result<PlannedTurn, ContextError> {
        if active_turn_start >= history.len() {
            return Err(ContextError::compaction(format!(
                "projected active turn history start {active_turn_start} is outside history length {}",
                history.len()
            )));
        }
        self.plan_turn_with_start(
            system_prompt,
            history,
            tools,
            contributed,
            Some(active_turn_start),
            history_index_offset,
            semantic_provenance,
            revisions,
            activation,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_turn_with_start(
        &self,
        system_prompt: Option<&str>,
        history: &[Message],
        tools: &[ToolSchema],
        contributed: &[ContextFragment],
        active_turn_start: Option<usize>,
        history_index_offset: usize,
        semantic_provenance: &[SummaryProvenance],
        revisions: &RunRevisions,
        activation: &[ActivatedCapability],
    ) -> Result<PlannedTurn, ContextError> {
        let mut fragments = self.fragments(
            system_prompt,
            history,
            history_index_offset,
            tools,
            contributed,
            active_turn_start,
        );
        let notes_in_place = self.notes_in_place();
        if notes_in_place {
            self.place_sent_notes(&mut fragments, history, history_index_offset);
        }
        apply_carriers(&mut fragments);

        // Replay the committed compaction before the budget check. Judging the
        // uncompacted history again would re-run compaction from scratch and
        // shift which fragments are bounded, rewriting the provider prefix.
        let memo = self
            .compaction_memo
            .lock()
            .expect("compaction memo lock poisoned")
            .clone();
        let (original, base) = match memo.replay(&fragments) {
            Some((replayed, _)) => (Some(fragments), replayed),
            None => (None, fragments),
        };
        let planned_base = base.clone();

        let (scale_ppm, observed) = {
            let calibration = self.calibration.lock().expect("calibration lock poisoned");
            (calibration.scale_ppm, calibration.observed.clone())
        };
        let sizer = CalibratedSizer {
            inner: self.sizer.as_ref(),
            scale_ppm,
            observed: &observed,
        };
        let compactor = self.compactor.as_ref().map(|inner| CapturingCompactor {
            inner,
            output: Mutex::new(None),
        });

        let mut planner = ContextPlanner::new(&self.profile, &sizer, self.policy.clone());
        if let Some(cap) = self.input_cap {
            planner = planner.with_input_cap(cap);
        }
        if let Some(endpoint) = &self.cache_endpoint_identity {
            planner = planner.with_cache_endpoint_identity(endpoint.clone());
        }
        if let Some(partition) = &self.cache_session_partition {
            planner = planner.with_cache_session_partition(partition.clone());
        }
        let previous = self
            .previous_cache
            .lock()
            .expect("cache plan lock poisoned")
            .clone();
        let plan = planner.plan_with_cache_and_revisions(
            base,
            compactor
                .as_ref()
                .map(|compactor| compactor as &dyn agent_runtime_context::Compactor),
            &self.cache_capability,
            previous.as_ref().map(|previous| &previous.plan),
            self.plan_inputs(revisions),
        )?;

        let compacted = compactor.and_then(CapturingCompactor::into_output);
        let sent: &[ContextFragment] = compacted.as_deref().unwrap_or(&planned_base);
        let memo = CompactionMemo::record(original.as_deref().unwrap_or(&planned_base), sent);
        let fragments_sent: BTreeMap<FragmentId, u32> = sent
            .iter()
            .map(|fragment| (fragment.id.clone(), self.sizer.size_fragment(fragment)))
            .collect();
        let raw_tokens = fragments_sent
            .values()
            .map(|&tokens| u64::from(tokens))
            .sum();
        // The closing run renders as one message, so it is kept whole or not
        // at all: a run with a note that is not `Public` moves as before.
        let notes = notes_in_place
            .then(|| agent_runtime_context::closing_notes(sent))
            .filter(|notes| {
                !notes.is_empty()
                    && notes
                        .iter()
                        .all(|fragment| fragment.sensitivity == Sensitivity::Public)
            })
            .map(|notes| {
                notes
                    .into_iter()
                    .map(|fragment| SentNote {
                        id: fragment.id.clone(),
                        kind: fragment.kind,
                        content: fragment.content.clone(),
                    })
                    .collect::<Vec<_>>()
            })
            .map(|notes| SentNotes {
                position: history_index_offset.saturating_add(history.len()),
                response: None,
                notes,
            });
        *self.staged.lock().expect("staged plan lock poisoned") = Some(StagedPlanState {
            plan: plan.fingerprint(),
            memo: std::sync::Arc::new(memo),
            sample: CalibrationSample {
                raw_tokens,
                fragments: std::sync::Arc::new(fragments_sent),
            },
            notes,
        });

        let plan = if semantic_provenance.is_empty() {
            plan
        } else {
            let mut outcome: CompactionOutcome = plan.compaction_outcome().clone();
            outcome.summarized.extend_from_slice(semantic_provenance);
            plan.with_compaction_outcome(outcome)
        };
        let manifest = self.manifest(&plan, revisions, activation);
        Ok(PlannedTurn { plan, manifest })
    }

    /// The extra revisions this runtime folds into every plan fingerprint.
    /// The context crate adds the optional image window — the registry,
    /// activation, compaction, and cache identities are the runtime's to know.
    fn plan_inputs(&self, revisions: &RunRevisions) -> PlanInputs {
        let mut inputs = PlanInputs::new()
            .with(REGISTRY_SNAPSHOT_KEY, revisions.registry_snapshot.as_str())
            .with(SCOPED_VIEW_KEY, revisions.scoped_view.as_str())
            .with(ACTIVATION_KEY, revisions.activation.as_str())
            .with(HARNESS_PIPELINE_KEY, revisions.harness_pipeline.as_str())
            .with(CACHE_POLICY_KEY, self.cache_capability.revision.as_str());
        if let Some(compactor) = &self.compactor {
            inputs = inputs.with(COMPACTION_POLICY_KEY, compactor.policy().revision.as_str());
        }
        if let Some(hosted_tools) = &self.hosted_tools {
            inputs = inputs.with("hosted_tools", hosted_tools.as_str());
        }
        inputs
    }

    pub(crate) fn sizer(&self) -> &dyn RequestSizer {
        self.sizer.as_ref()
    }

    pub(crate) fn summary_input(
        &self,
        system: Option<&str>,
        history: &[Message],
        offset: usize,
        tools: &[ToolSchema],
        contributed: &[ContextFragment],
        active: Option<usize>,
    ) -> Result<u64, ContextError> {
        let mut fragments = self.fragments(system, history, offset, tools, contributed, active);
        if self.notes_in_place() {
            self.place_sent_notes(&mut fragments, history, offset);
        }
        apply_carriers(&mut fragments);
        let calibration = self.calibration.lock().expect("calibration lock poisoned");
        let sizer = CalibratedSizer {
            inner: self.sizer(),
            scale_ppm: calibration.scale_ppm,
            observed: &calibration.observed,
        };
        ContextPlanner::new(&self.profile, &sizer, self.policy.clone())
            .input_before_compaction(fragments)
            .map(u64::from)
    }

    /// Turns the host's inputs into versioned fragments.
    fn fragments(
        &self,
        system_prompt: Option<&str>,
        history: &[Message],
        history_index_offset: usize,
        tools: &[ToolSchema],
        contributed: &[ContextFragment],
        active_turn_start: Option<usize>,
    ) -> Vec<ContextFragment> {
        let mut fragments = Vec::new();
        let exchanges = extract_tool_exchanges(history);
        let conversation_pairings = conversation_pairings_from(history, &exchanges);

        let mut older_intra_turn_exchange_group: BTreeMap<usize, ConversationGroupId> =
            BTreeMap::new();
        if let Some(turn_start) = active_turn_start {
            let completed_intra_turn: Vec<&ExtractedToolExchange> = exchanges
                .iter()
                .filter(|extracted| {
                    extracted.assistant_index > turn_start && extracted.is_complete()
                })
                .collect();
            let optional_count = completed_intra_turn
                .len()
                .saturating_sub(RECENT_INTRA_TURN_EXCHANGES_TO_KEEP_REQUIRED);
            let abs_turn_start = history_index_offset.saturating_add(turn_start);
            for extracted in &completed_intra_turn[..optional_count] {
                let abs_assistant_index =
                    history_index_offset.saturating_add(extracted.assistant_index);
                let group = ConversationGroupId::new(format!(
                    "turn:{abs_turn_start}:exchange:{abs_assistant_index}"
                ));
                older_intra_turn_exchange_group.insert(extracted.assistant_index, group.clone());
                for &result_index in &extracted.result_indices {
                    older_intra_turn_exchange_group.insert(result_index, group.clone());
                }
            }
        }

        if let Some(prompt) = system_prompt {
            fragments.push(ContextFragment::new(
                "system",
                FragmentKind::SystemInstruction,
                FragmentSource::Host,
                RegistryRevision::from_content(prompt),
                FragmentContent::Text(prompt.to_owned()),
            ));
        }

        for (index, schema) in tools.iter().enumerate() {
            let revision =
                RegistryRevision::from_content(schema.input_schema.to_string().as_bytes());
            fragments.push(
                ContextFragment::new(
                    format!("tool:{}", schema.name),
                    FragmentKind::ToolSchema,
                    FragmentSource::Host,
                    revision,
                    FragmentContent::Tool(Box::new(schema.clone())),
                )
                .with_priority(index as i32),
            );
        }

        fragments.extend(contributed.iter().cloned());

        let mut group_start: Option<usize> = None;
        let producer = self.reasoning_producer();
        let replay_envelopes = !tools.iter().any(|tool| tool.name == REGISTRY_CALL);
        let mut envelope_ids = BTreeSet::new();
        for (index, message) in history.iter().enumerate() {
            let absolute_index = history_index_offset.saturating_add(index);
            // The single place reasoning is shed from a request. History
            // before the active turn is an earlier turn; with no active turn
            // in this view, all of it is. Canonical history is not touched,
            // and an omitted message keeps its index so fragment ids and
            // compaction provenance still address history by position.
            let unsigned = if active_turn_start.is_some_and(|start| index >= start) {
                UnsignedReasoning::Active
            } else if self.replays_prior_reasoning {
                UnsignedReasoning::Recorded
            } else {
                UnsignedReasoning::Omit
            };
            let Some(mut message) = message.for_reasoning_replay(
                &producer,
                unsigned,
                self.requires_nonempty_assistant_content,
            ) else {
                continue;
            };
            // On a switch away from in-place loading, strict adapters require
            // matching call/result names and object arguments. Project only
            // their request copy; the journal retains the executed tool name.
            if replay_envelopes {
                for part in &mut message.content {
                    match part {
                        ContentPart::ToolCall(call) if call.name == REGISTRY_CALL => {
                            envelope_ids.insert(call.id.clone());
                            if let Some(raw) = call.arguments.as_str()
                                && let Ok(object @ serde_json::Value::Object(_)) =
                                    serde_json::from_str(raw)
                            {
                                call.arguments = object;
                            }
                        }
                        ContentPart::ToolResult(result) if envelope_ids.remove(&result.call_id) => {
                            result.name = REGISTRY_CALL.to_owned();
                        }
                        _ => {}
                    }
                }
            }
            // Before the active turn, user messages begin historical groups.
            // From the accepted input onward, later user-role injections
            // remain part of the same active group.
            if message.role == Role::User && active_turn_start.is_none_or(|start| index <= start) {
                group_start = Some(absolute_index);
            }
            // History is optional so compaction has something it is allowed to
            // work with. Within an active turn, the accepted user input, any
            // mid-turn user steers, the most recent `K` completed tool
            // exchanges, and any trailing/in-flight messages stay required;
            // older completed intra-turn exchanges become optional atomic
            // exchange groups while remaining `CacheClass::Ephemeral`.
            let is_current_input = Some(index) == active_turn_start;
            let is_active_continuation = active_turn_start.is_some_and(|current| index >= current);
            let older_intra_turn_group = older_intra_turn_exchange_group.get(&index);
            let kind = match message.role {
                Role::Tool => FragmentKind::ToolResult,
                Role::User if is_current_input => FragmentKind::UserInput,
                _ => FragmentKind::History,
            };
            let conversation_group = older_intra_turn_group.cloned().unwrap_or_else(|| {
                ConversationGroupId::new(format!(
                    "turn:{}",
                    group_start
                        .map(|start| start.to_string())
                        .unwrap_or_else(|| "preamble".to_owned())
                ))
            });
            // A serving-turn system message may contain protected child
            // replies. It is history, never a public tail note or a turn start.
            let sensitivity = if message.role == Role::System && is_active_continuation {
                Sensitivity::Sensitive
            } else {
                Sensitivity::Internal
            };
            let revision = RegistryRevision::from_content(message.joined_text());
            let fragment = ContextFragment::new(
                format!("history:{absolute_index}"),
                kind,
                FragmentSource::History,
                revision,
                FragmentContent::Message(message),
            )
            .with_sensitivity(sensitivity)
            .with_priority(absolute_index as i32)
            .with_position(ContextPosition::new(
                ContextLane::Conversation,
                absolute_index as u64,
            ))
            .in_conversation_group(conversation_group)
            .paired_with_many(conversation_pairings[index].iter().cloned())
            // Committed history is immutable and append-only, which is
            // exactly what a prefix cache reuses. The active turn is the
            // changing tail, however: it must end the identity's stable
            // leading prefix even while it remains required for planning.
            .with_cache_class(if is_active_continuation {
                CacheClass::Ephemeral
            } else {
                CacheClass::Stable
            });
            let keep_required = is_active_continuation && older_intra_turn_group.is_none();
            fragments.push(if keep_required {
                fragment
            } else {
                fragment.optional()
            });
        }

        fragments
    }

    /// Builds the audit manifest for a completed plan. Records identifiers,
    /// hashes, classifications, and counts — never fragment content.
    fn manifest(
        &self,
        plan: &ContextPlan,
        revisions: &RunRevisions,
        activation: &[ActivatedCapability],
    ) -> RunManifest {
        let cache_fingerprint = plan
            .cache_plan()
            .map(CachePlan::fingerprint)
            .unwrap_or_else(|| Fingerprint::of_fields(["no-cache-plan"]));

        let segments: Vec<ContextSegmentRecord> = plan
            .segments()
            .iter()
            .map(|segment| {
                ContextSegmentRecord::new(
                    segment.fragment.as_str(),
                    segment.kind.as_str(),
                    map_sensitivity(segment.sensitivity),
                    segment.content_hash.clone(),
                    segment.tokens,
                )
            })
            .collect();

        let summaries: Vec<SummaryCoverage> = plan
            .compaction_outcome()
            .summarized
            .iter()
            .map(|provenance| {
                SummaryCoverage::new(
                    SegmentId::new(provenance.summary.as_str()),
                    provenance
                        .covers
                        .iter()
                        .map(|id| SegmentId::new(id.as_str()))
                        .collect(),
                )
            })
            .collect();

        let lossless_summaries: Vec<LosslessSummaryRecord> = plan
            .compaction_outcome()
            .summarized
            .iter()
            .filter_map(|provenance| {
                provenance
                    .lossless
                    .as_ref()
                    .map(|lossless| map_lossless_summary(provenance, lossless))
            })
            .collect();

        let mut policy_revisions = PolicyRevisions::new()
            .with_tokenizer(plan.sizer_revision().clone())
            .with_context_policy(component("context_policy", self.policy.revision.clone()));
        if let Some(adapter) = &self.profile.request_adapter {
            policy_revisions = policy_revisions.with_request_adapter(adapter.clone());
        }
        if let Some(compactor) = &self.compactor {
            policy_revisions = policy_revisions.with_compaction_policy(component(
                "compaction_policy",
                compactor.policy().revision.clone(),
            ));
        }
        if let Some(cache_policy) = &self.profile.cache_policy {
            policy_revisions = policy_revisions.with_cache_policy(cache_policy.clone());
        }

        RunManifest::new(
            revisions.registry_snapshot.clone(),
            revisions.scoped_view.clone(),
            ModelResolution::new(
                self.provider_name.clone(),
                self.profile.model.clone(),
                self.profile.fingerprint(),
                self.profile.provenance.clone(),
            ),
            CapabilityResolution::new(RegistryRevision::new(
                crate::capability::DETERMINISTIC_RETRIEVER_REVISION,
            )),
            plan.fingerprint(),
            cache_fingerprint,
        )
        .with_cache_identity(
            plan.cache_plan()
                .and_then(|cache| cache.cache_identity().cloned()),
        )
        .with_policy_revisions(policy_revisions)
        .with_activation(activation.to_vec())
        .with_segments(segments)
        .with_summaries(summaries)
        .with_lossless_summaries(lossless_summaries)
    }
}

#[derive(Debug)]
struct ExtractedToolExchange {
    assistant_index: usize,
    exchange: ToolExchange,
    result_indices: Vec<usize>,
}

impl ExtractedToolExchange {
    /// Whether every tool call in the assistant message has a matching tool
    /// result in `results` and every tool result in `results` belongs to this
    /// exchange's `call_ids`.
    fn is_complete(&self) -> bool {
        if self.exchange.call_ids.is_empty() || self.result_indices.is_empty() {
            return false;
        }
        let mut answered = BTreeSet::new();
        for message in &self.exchange.results {
            let mut has_result = false;
            for call_id in message.content.iter().filter_map(tool_result_call_id) {
                has_result = true;
                if !self.exchange.call_ids.contains(call_id) {
                    return false;
                }
                answered.insert(call_id);
            }
            if !has_result {
                return false;
            }
        }
        self.exchange
            .call_ids
            .iter()
            .all(|call_id| answered.contains(call_id))
    }
}

/// Extracts each assistant tool-call message and its contiguous result
/// messages as one multi-call exchange. An incomplete exchange is retained:
/// the context planner will then reject its missing call/result pairing
/// rather than silently treating it as ordinary history.
fn extract_tool_exchanges(history: &[Message]) -> Vec<ExtractedToolExchange> {
    let mut exchanges = Vec::new();
    for (assistant_index, assistant) in history.iter().enumerate() {
        if assistant.role != Role::Assistant {
            continue;
        }
        let call_ids: BTreeSet<ToolCallId> =
            assistant.tool_calls().map(|call| call.id.clone()).collect();
        if call_ids.is_empty() {
            continue;
        }

        let mut results = Vec::new();
        let mut result_indices = Vec::new();
        for (index, message) in history.iter().enumerate().skip(assistant_index + 1) {
            if message.role != Role::Tool {
                break;
            }
            if message
                .content
                .iter()
                .filter_map(tool_result_call_id)
                .any(|call| call_ids.contains(call))
            {
                results.push(message.clone());
                result_indices.push(index);
            }
        }
        exchanges.push(ExtractedToolExchange {
            assistant_index,
            exchange: ToolExchange {
                assistant: assistant.clone(),
                call_ids,
                results,
            },
            result_indices,
        });
    }
    exchanges
}

/// Every effective call/result pairing attached to each message. Orphan tool
/// results are retained so validation fails closed; assistant multi-call
/// messages are populated from their extracted [`ToolExchange`].
fn conversation_pairings_from(
    history: &[Message],
    exchanges: &[ExtractedToolExchange],
) -> Vec<BTreeSet<ToolCallId>> {
    let mut pairings = vec![BTreeSet::new(); history.len()];
    for (index, message) in history.iter().enumerate() {
        pairings[index].extend(
            message
                .content
                .iter()
                .filter_map(tool_result_call_id)
                .cloned(),
        );
    }
    for extracted in exchanges {
        pairings[extracted.assistant_index].extend(extracted.exchange.call_ids.iter().cloned());
        for (&index, message) in extracted
            .result_indices
            .iter()
            .zip(extracted.exchange.results.iter())
        {
            pairings[index].extend(
                message
                    .content
                    .iter()
                    .filter_map(tool_result_call_id)
                    .cloned(),
            );
        }
    }
    pairings
}

fn tool_result_call_id(part: &ContentPart) -> Option<&ToolCallId> {
    match part {
        ContentPart::ToolResult(result) => Some(&result.call_id),
        _ => None,
    }
}

/// Builds a `ComponentRef` for a runtime-owned policy that has a revision but
/// no registry entry of its own.
fn component(name: &str, revision: RegistryRevision) -> agent_runtime_core::catalog::ComponentRef {
    agent_runtime_core::catalog::ComponentRef::new(
        agent_runtime_registry::RegistryId::context_policy(name),
        revision,
    )
}

/// Maps neutral context-layer lossless metadata into the core manifest
/// vocabulary without importing the LCM package into either layer.
fn map_lossless_summary(
    provenance: &SummaryProvenance,
    lossless: &LosslessSummaryProvenance,
) -> LosslessSummaryRecord {
    let classification = LosslessSummaryClassification {
        sensitivity: map_sensitivity(lossless.classification.sensitivity),
        trust: lossless.classification.trust,
        guard_revision: lossless.classification.guard_revision.clone(),
        guard_revisions: lossless.classification.guard_revisions.clone(),
        transformation_revision: lossless.classification.transformation_revision.clone(),
        transformation_revisions: lossless.classification.transformation_revisions.clone(),
    };
    let producer = match &lossless.producer {
        ContextLosslessSummaryProducer::Deterministic { algorithm_revision } => {
            LosslessSummaryProducer::Deterministic {
                algorithm_revision: algorithm_revision.clone(),
            }
        }
        ContextLosslessSummaryProducer::Model {
            model_id,
            model_revision,
            purpose,
            escalation_level,
        } => LosslessSummaryProducer::Model {
            model_id: model_id.clone(),
            model_revision: model_revision.clone(),
            purpose: purpose.clone(),
            escalation_level: *escalation_level,
        },
    };
    LosslessSummaryRecord {
        summary: SegmentId::new(provenance.summary.as_str()),
        covered: provenance
            .covers
            .iter()
            .map(|id| SegmentId::new(id.as_str()))
            .collect(),
        timeline_id: lossless.timeline_id.clone(),
        node_id: lossless.node_id.clone(),
        dag_revision: lossless.dag_revision,
        node_revision: lossless.node_revision,
        authorization_revision: lossless.authorization_revision.clone(),
        store_revision: lossless.store_revision.clone(),
        store_view_revision: lossless.store_view_revision.clone(),
        source_range_start: lossless.source_range_start,
        source_range_end: lossless.source_range_end,
        covered_count: lossless.covered_count,
        source_tokens: lossless.source_tokens,
        token_count: lossless.token_count,
        source_fingerprint: lossless.source_fingerprint.clone(),
        policy_revision: lossless.policy_revision.clone(),
        algorithm_revision: lossless.algorithm_revision.clone(),
        sizer_revision: lossless.sizer_revision.clone(),
        summary_revision: lossless.summary_revision.clone(),
        classification,
        producer,
        child_node_ids: lossless.child_node_ids.clone(),
        operation_id: lossless.operation_id.clone(),
        operation_fingerprint: lossless.operation_fingerprint.clone(),
    }
}

/// Maps the context crate's classification onto core's manifest vocabulary.
/// They are deliberately separate types so core does not depend on the context
/// crate; this is the one place they meet.
fn map_sensitivity(sensitivity: Sensitivity) -> SegmentSensitivity {
    match sensitivity {
        Sensitivity::Public => SegmentSensitivity::Public,
        Sensitivity::Internal => SegmentSensitivity::Internal,
        Sensitivity::Sensitive => SegmentSensitivity::Sensitive,
        Sensitivity::Secret => SegmentSensitivity::Secret,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime_context::compaction::{CompactionPolicy, StructuralCompactor};
    use agent_runtime_context::sizing::CharRatioSizer;
    use agent_runtime_core::catalog::ModelLimits;
    use agent_runtime_core::content::{ContentPart, ToolCall, ToolResultBlock, UserInput};
    use agent_runtime_core::ids::ToolCallId;
    use agent_runtime_core::provider::{Capabilities, ModelId};
    use agent_runtime_core::store::SessionStateSensitivity;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn profile(context_tokens: u32) -> ResolvedModelProfile {
        ResolvedModelProfile {
            provider: "fake".into(),
            model: ModelId::new("fake"),
            aliases: Vec::new(),
            limits: ModelLimits::new(context_tokens, context_tokens, 256),
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            capabilities: Capabilities::basic_streaming(),
            tokenizer: None,
            request_adapter: None,
            cache_policy: None,
            provenance: BTreeMap::new(),
        }
    }

    /// One active turn of `steps` read exchanges. Earlier outputs are larger,
    /// so largest-first bounding reaches further back as history grows.
    fn tool_loop(steps: usize) -> Vec<Message> {
        let mut history = vec![Message::user("implement the feature")];
        for step in 0..steps {
            let call_id = ToolCallId::new(format!("call-{step}"));
            history.push(Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                id: call_id.clone(),
                name: "read".into(),
                arguments: serde_json::json!({"step": step}),
            })]));
            history.push(Message::tool_result(ToolResultBlock {
                call_id,
                name: "read".into(),
                content: vec![ContentPart::text(format!(
                    "step-{step}-output: {}",
                    "o".repeat(3_000 - 200 * step)
                ))],
                is_error: false,
            }));
        }
        history
    }

    fn compacting_planner() -> RunPlanner {
        RunPlanner::new(
            profile(3_200),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 200, 0),
            Some(StructuralCompactor::new(CompactionPolicy::new(
                RegistryRevision::new("compact-replay-1"),
                2_400,
                2_000,
            ))),
            ProviderCacheCapability::none(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        )
    }

    fn plan_loop(planner: &RunPlanner, history: &[Message]) -> PlannedTurn {
        planner
            .plan_activated_turn_from(
                Some("system"),
                history,
                &[],
                &[],
                0,
                planner.revisions(),
                &[],
            )
            .expect("the tool loop fits after compaction")
    }

    /// Requirement "Compaction decisions replay across requests".
    #[test]
    fn a_committed_compaction_replays_so_the_next_request_keeps_its_prefix() {
        let planner = compacting_planner();
        let history = tool_loop(10);
        let first = plan_loop(&planner, &history);
        assert!(!first.plan.compaction_outcome().bounded.is_empty());
        planner.commit_provider_plan(&first.plan);

        // Two more exchanges: the replayed set still fits the budget, while a
        // from-scratch compaction back to the low watermark must bound more.
        let grown = tool_loop(12);
        assert_eq!(grown[..history.len()], history[..]);
        let second = plan_loop(&planner, &grown);

        // The replayed set plus the new exchanges still fits, so the whole first
        // request renders byte for byte as the start of the second.
        let unchanged = first.plan.messages().len();
        assert!(second.plan.compaction_outcome().is_noop());
        assert_eq!(
            second.plan.messages()[..unchanged],
            first.plan.messages()[..unchanged],
        );

        // Without the memo, the same request is compacted from scratch and
        // bounds a different set, which is the regression this guards.
        let fresh = plan_loop(&compacting_planner(), &grown);
        assert_ne!(
            fresh.plan.messages()[..unchanged],
            first.plan.messages()[..unchanged],
        );
    }

    /// Requirement "Compaction decisions replay across requests".
    #[test]
    fn a_replayed_set_still_over_budget_compacts_on_top() {
        let planner = compacting_planner();
        let history = tool_loop(10);
        let first = plan_loop(&planner, &history);
        let replayed = first.plan.compaction_outcome().bounded.clone();
        assert!(!replayed.is_empty());
        planner.commit_provider_plan(&first.plan);

        // Large new exchanges push the replayed set back over the budget.
        let mut grown = history.clone();
        for step in 10..14 {
            let call_id = ToolCallId::new(format!("call-{step}"));
            grown.push(Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                id: call_id.clone(),
                name: "read".into(),
                arguments: serde_json::json!({"step": step}),
            })]));
            grown.push(Message::tool_result(ToolResultBlock {
                call_id,
                name: "read".into(),
                content: vec![ContentPart::text("n".repeat(3_000))],
                is_error: false,
            }));
        }
        let second = plan_loop(&planner, &grown);
        let fresh = second.plan.compaction_outcome();
        assert!(!fresh.is_noop(), "the replayed set no longer fits");
        // The outcome reports only the fresh compaction, and every fragment the
        // first compaction bounded is sent exactly as before.
        for id in &replayed {
            assert!(
                !fresh.bounded.contains(id),
                "{id:?} was replayed, not re-bounded"
            );
            let hash = |plan: &ContextPlan| {
                plan.segments()
                    .iter()
                    .find(|segment| &segment.fragment == id)
                    .map(|segment| segment.content_hash.clone())
            };
            assert_eq!(hash(&second.plan), hash(&first.plan), "{id:?} changed");
            assert!(hash(&second.plan).is_some(), "{id:?} was evicted");
        }
    }

    #[test]
    fn fitting_history_above_the_watermark_keeps_even_large_tool_results_whole() {
        let planner = compacting_planner();
        let mut history = parallel_exchange_history(true, &"x".repeat(3_000));
        history[0] = Message::user("u".repeat(4_400));
        let fitting = planner.plan_turn(None, &history, &[]).unwrap().plan;
        assert!(fitting.input_tokens() > 2_400 && fitting.input_tokens() <= 3_000);
        assert!(fitting.compaction_outcome().is_noop());
        assert_eq!(fitting.messages(), history);

        // With a larger question, shortening just one result would fit the
        // budget, but both are needed to reach the 2,000-token low watermark.
        history[5] = Message::user("q".repeat(2_000));
        let overflow = planner.plan_turn(None, &history, &[]).unwrap().plan;
        assert_eq!(
            overflow.compaction_outcome().bounded,
            [FragmentId::new("history:2"), FragmentId::new("history:3")]
        );
        assert!(overflow.input_tokens() <= 2_000);
        assert_eq!(overflow.messages()[..2], history[..2]);
        assert_eq!(overflow.messages()[4..], history[4..]);
    }

    #[test]
    fn overflow_replay_changes_only_the_next_tool_result_when_space_runs_out() {
        let planner = compacting_planner();
        let mut history = tool_loop(2);
        history[0] = Message::user("u".repeat(9_600));
        history.insert(3, Message::user("check again"));
        let ContentPart::ToolResult(block) = &mut history[5].content[0] else {
            unreachable!()
        };
        block.content = vec![ContentPart::text("o".repeat(1_200))];
        let first = planner.plan_turn(None, &history, &[]).unwrap().plan;
        assert_eq!(
            first.compaction_outcome().bounded,
            [FragmentId::new("history:2")]
        );
        assert!(first.input_tokens() + first.compaction_outcome().reclaimed_tokens > 3_000);
        assert!(first.input_tokens() > 2_400 && first.input_tokens() < 3_000);
        assert_eq!(first.messages()[0], history[0]);
        planner.commit_provider_plan(&first);

        // The second result is now optional, but the replayed request still fits.
        history.push(Message::text(Role::Assistant, "done"));
        history.push(Message::user("next"));
        let second = planner.plan_turn(None, &history, &[]).unwrap().plan;
        assert!(second.compaction_outcome().is_noop());
        assert!(second.messages().starts_with(first.messages()));
        planner.commit_provider_plan(&second);

        history.push(Message::text(Role::Assistant, "done"));
        history.push(Message::user("n".repeat(1_000)));
        let third = planner.plan_turn(None, &history, &[]).unwrap().plan;
        assert!(third.input_tokens() + third.compaction_outcome().reclaimed_tokens > 3_000);
        assert_eq!(
            third.compaction_outcome().bounded,
            [FragmentId::new("history:5")]
        );
        assert_eq!(third.messages()[..5], second.messages()[..5]);
        assert_ne!(third.messages()[5], second.messages()[5]);
    }

    #[test]
    fn an_uncommitted_plan_does_not_seed_replay() {
        let planner = compacting_planner();
        let history = tool_loop(10);
        let first = plan_loop(&planner, &history);
        assert!(!first.plan.compaction_outcome().is_noop());
        assert!(
            planner
                .compaction_memo
                .lock()
                .expect("compaction memo lock poisoned")
                .is_empty()
        );
    }

    /// Requirement "Volatile harness state trails the conversation".
    #[test]
    fn a_tail_todo_revision_keeps_the_history_prefix() {
        fn todo(revision: u32) -> ContextFragment {
            ContextFragment::new(
                "harness:todo-plan",
                FragmentKind::Continuation,
                FragmentSource::Host,
                RegistryRevision::new(format!("todo-plan-{revision}")),
                FragmentContent::Text(format!("<todo_plan revision=\"{revision}\">")),
            )
            .with_position(ContextPosition::new(ContextLane::TailContext, 10_000))
            .with_cache_class(CacheClass::NoCache)
        }
        let planner = planner(100_000);
        let history = tool_loop(2);
        let plan = |history: &[Message], revision| {
            planner
                .plan_activated_turn_from(
                    Some("system"),
                    history,
                    &[],
                    &[todo(revision)],
                    0,
                    planner.revisions(),
                    &[],
                )
                .expect("plan")
        };
        let first = plan(&history, 1);
        let second = plan(&tool_loop(3), 2);

        let sent = first.plan.messages().len() - 1;
        assert_eq!(
            second.plan.messages()[..sent],
            first.plan.messages()[..sent]
        );
        assert!(
            second
                .plan
                .messages()
                .last()
                .expect("todo message")
                .joined_text()
                .contains("revision=\"2\"")
        );
    }

    /// A tool loop whose first exchange wrote revision 1 of a large plan.
    fn planned_loop(steps: usize) -> Vec<Message> {
        let mut history = tool_loop(steps);
        let call_id = ToolCallId::new("call-plan");
        history.insert(
            1,
            Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                id: call_id.clone(),
                name: "write_todos".into(),
                arguments: serde_json::json!({"items": []}),
            })]),
        );
        history.insert(
            2,
            Message::tool_result(ToolResultBlock {
                call_id,
                name: "write_todos".into(),
                content: vec![ContentPart::text(format!(
                    r#"{{"revision":1,"items":"{}"}}"#,
                    "p".repeat(2_900)
                ))],
                is_error: false,
            }),
        );
        history
    }

    fn carried_plan(carrier: &str, content: Fingerprint) -> ContextFragment {
        ContextFragment::new(
            "harness:todo-plan",
            FragmentKind::Continuation,
            FragmentSource::Host,
            RegistryRevision::new("todo-plan-1"),
            FragmentContent::Text("<todo_plan revision=\"1\">".into()),
        )
        .with_position(ContextPosition::new(ContextLane::TailContext, 10_000))
        .with_cache_class(CacheClass::NoCache)
        .carried_by(carrier, content)
    }

    fn plan_with(planner: &RunPlanner, history: &[Message], plan: ContextFragment) -> PlannedTurn {
        planner
            .plan_activated_turn_from(
                Some("system"),
                history,
                &[],
                &[plan],
                0,
                planner.revisions(),
                &[],
            )
            .expect("the loop fits after compaction")
    }

    fn sends_plan(turn: &PlannedTurn) -> bool {
        turn.plan
            .segments()
            .iter()
            .any(|segment| segment.fragment.as_str() == "harness:todo-plan")
    }

    /// Requirement "Volatile harness state trails the conversation".
    #[test]
    fn a_carried_plan_is_omitted_and_its_carrier_is_kept_from_compaction() {
        let history = planned_loop(10);
        let carrier = FragmentContent::Message(history[2].clone()).fingerprint();

        // Not carried: compaction bounds the large plan result and the plan
        // trails the conversation instead.
        let uncarried = plan_with(
            &compacting_planner(),
            &history,
            carried_plan("history:99", carrier.clone()),
        );
        let bounded = &uncarried.plan.compaction_outcome().bounded;
        assert!(
            bounded.iter().any(|id| id.as_str() == "history:2"),
            "precondition: compaction would bound the plan result; bounded {bounded:?}"
        );
        assert!(sends_plan(&uncarried));

        // Carried: the result is sent whole, so the plan is not repeated.
        let carried = plan_with(
            &compacting_planner(),
            &history,
            carried_plan("history:2", carrier),
        );
        let outcome = carried.plan.compaction_outcome();
        assert!(!outcome.is_noop(), "the loop still needs compaction");
        for id in ["history:1", "history:2"] {
            assert!(
                !outcome.bounded.iter().any(|bounded| bounded.as_str() == id)
                    && !outcome.evicted.iter().any(|evicted| evicted.as_str() == id),
                "{id} carries the plan"
            );
        }
        assert!(!sends_plan(&carried));
        assert!(
            carried
                .plan
                .messages()
                .iter()
                .any(|message| message.content.iter().any(|part| matches!(
                    part,
                    ContentPart::ToolResult(block) if block.content.iter().any(|content| content
                        .as_text()
                        .is_some_and(|text| text.contains(&"p".repeat(2_900))))
                )))
        );
    }

    /// Requirement "Volatile harness state trails the conversation".
    #[test]
    fn a_plan_whose_carrier_changed_trails_the_conversation() {
        let history = planned_loop(2);
        let stale = FragmentContent::Text("bounded".into()).fingerprint();
        let turn = plan_with(
            &planner(100_000),
            &history,
            carried_plan("history:2", stale),
        );
        assert!(sends_plan(&turn));
        assert!(
            turn.plan
                .messages()
                .last()
                .expect("plan message")
                .joined_text()
                .contains("<todo_plan")
        );
    }

    /// A signed-reasoning tool loop, as the ChatGPT adapter records it.
    fn signed_loop(steps: usize) -> Vec<Message> {
        let mut history = vec![Message::user("implement the feature")];
        for step in 0..steps {
            let call_id = ToolCallId::new(format!("call-{step}"));
            history.push(Message::assistant(vec![
                // The ChatGPT adapter records an unsigned summary beside the
                // encrypted reasoning. Compaction strips the summary first.
                ContentPart::Reasoning {
                    text: format!("**Reading step {step}**"),
                    redacted: false,
                    signature: None,
                    producer: None,
                },
                ContentPart::Reasoning {
                    text: String::new(),
                    redacted: true,
                    signature: Some("e".repeat(3_000)),
                    producer: None,
                },
                ContentPart::ToolCall(ToolCall {
                    id: call_id.clone(),
                    name: "read".into(),
                    arguments: serde_json::json!({"step": step}),
                }),
            ]));
            history.push(Message::tool_result(ToolResultBlock {
                call_id,
                name: "read".into(),
                content: vec![ContentPart::text("o".repeat(2_400))],
                is_error: false,
            }));
        }
        history
    }

    /// Requirements "Provider-calibrated input estimates" and "Compaction
    /// decisions replay across requests", together.
    #[test]
    fn calibrated_compaction_cuts_only_what_growth_needs() {
        let planner = RunPlanner::new(
            profile(400_000),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 200, 0),
            Some(StructuralCompactor::new(CompactionPolicy::new(
                RegistryRevision::new("compact-calibrated-1"),
                300_000,
                250_000,
            ))),
            ProviderCacheCapability::none(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        )
        .with_input_cap(20_000);
        let raw_planner = RunPlanner::new(
            profile(400_000),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 200, 0),
            None,
            ProviderCacheCapability::none(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        );
        let mut steps = 4;
        let mut last = plan_loop(&planner, &signed_loop(steps));
        // Calibrate on every request as the driver does: the provider
        // reports 60% of the raw estimate.
        loop {
            planner.commit_provider_plan(&last.plan);
            let raw = u64::from(
                plan_loop(&raw_planner, &signed_loop(steps))
                    .plan
                    .input_tokens(),
            );
            planner.observe_provider_input(raw * 6 / 10);
            steps += 1;
            let next = plan_loop(&planner, &signed_loop(steps));
            if !next.plan.compaction_outcome().is_noop() {
                let outcome = next.plan.compaction_outcome();
                assert!(
                    outcome.evicted.is_empty(),
                    "bounding tool results suffices; evicted {:?}",
                    outcome.evicted
                );
                // History entries alternate assistant (odd) and tool result
                // (even). Stripping reasoning summaries shrinks every assistant
                // message a little; that must not raise their estimates and
                // force many more tool results to be bounded than one step of
                // growth needs.
                let bounded_results = outcome
                    .bounded
                    .iter()
                    .filter_map(|id| id.as_str().strip_prefix("history:"))
                    .filter_map(|index| index.parse::<usize>().ok())
                    .filter(|index| index % 2 == 0)
                    .count();
                assert!(
                    bounded_results <= 3,
                    "one step of growth bounded {bounded_results} tool results"
                );
                break;
            }
            assert!(steps < 200, "the loop never crossed the budget");
            last = next;
        }
    }

    fn calibration_planner() -> RunPlanner {
        planner(200_000)
    }

    /// Requirement "Provider-calibrated input estimates".
    #[test]
    fn provider_input_scales_only_the_fragments_it_observed() {
        let system = "s".repeat(80_000);
        let planner = calibration_planner();
        let first = planner
            .plan_turn(Some(&system), &[Message::user("hi")], &[])
            .unwrap();
        planner.commit_provider_plan(&first.plan);
        let raw_first = u64::from(first.plan.input_tokens());
        planner.observe_provider_input(raw_first / 2);

        let next = [Message::user("hi"), Message::text(Role::Assistant, "ok")];
        let calibrated = planner.plan_turn(Some(&system), &next, &[]).unwrap();
        let uncalibrated = calibration_planner()
            .plan_turn(Some(&system), &next, &[])
            .unwrap();

        let observed: BTreeSet<String> = first
            .plan
            .segments()
            .iter()
            .map(|segment| segment.fragment.as_str().to_owned())
            .collect();
        let scale = (raw_first / 2) * CALIBRATION_MARGIN_PPM / raw_first;
        let expected: u32 = uncalibrated
            .plan
            .segments()
            .iter()
            .map(|segment| {
                if observed.contains(segment.fragment.as_str()) {
                    (u64::from(segment.tokens) * scale).div_ceil(1_000_000) as u32
                } else {
                    segment.tokens
                }
            })
            .sum();
        assert!(
            uncalibrated
                .plan
                .segments()
                .iter()
                .any(|segment| !observed.contains(segment.fragment.as_str())),
            "the new assistant message was not observed"
        );
        assert_eq!(
            calibrated.plan.input_tokens(),
            expected,
            "observed fragments are scaled; the new assistant message is not"
        );
    }

    #[test]
    fn small_or_unmatched_reports_do_not_calibrate() {
        let system = "s".repeat(80_000);
        let planner = calibration_planner();
        let first = planner
            .plan_turn(Some(&system), &[Message::user("hi")], &[])
            .unwrap();
        // Usage without a commit has no request to calibrate.
        planner.observe_provider_input(1_000);
        planner.commit_provider_plan(&first.plan);
        planner.observe_provider_input(1_000);
        let next = planner
            .plan_turn(Some(&system), &[Message::user("hi")], &[])
            .unwrap();
        assert_eq!(next.plan.input_tokens(), first.plan.input_tokens());
    }

    #[test]
    fn calibration_scale_is_bounded() {
        let system = "s".repeat(80_000);
        let planner = calibration_planner();
        let first = planner
            .plan_turn(Some(&system), &[Message::user("hi")], &[])
            .unwrap();
        planner.commit_provider_plan(&first.plan);
        planner.observe_provider_input(u64::from(first.plan.input_tokens()) * 100);
        assert_eq!(
            planner
                .calibration
                .lock()
                .expect("calibration lock poisoned")
                .scale_ppm,
            MAX_CALIBRATION_SCALE_PPM as u32
        );
    }

    fn planner(context_tokens: u32) -> RunPlanner {
        RunPlanner::new(
            profile(context_tokens),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 64, 0),
            None,
            ProviderCacheCapability::none(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        )
    }

    fn history(texts: &[&str]) -> Vec<Message> {
        texts
            .iter()
            .map(|text| UserInput::text(*text).into_message())
            .collect()
    }

    fn hosted_tools_planner(tools: &[HostedTool]) -> RunPlanner {
        RunPlanner::new(
            profile(8_000),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 64, 0),
            None,
            ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        )
        .with_hosted_tools(tools)
        .with_cache_endpoint_identity(CacheEndpointIdentity::from_opaque(
            "test-endpoint",
            RegistryRevision::new("endpoint-1"),
        ))
        .fork_session(&agent_runtime_core::ids::SessionId::new("same-session"))
    }

    #[test]
    fn hosted_tools_changes_plan_and_cache_identity_deterministically() {
        use agent_runtime_core::provider::CacheIdentity;

        let declarations = [
            vec![],
            vec![HostedTool::WebSearch { max_uses: None }],
            vec![HostedTool::WebSearch { max_uses: Some(5) }],
            vec![HostedTool::WebSearch { max_uses: Some(6) }],
            vec![
                HostedTool::WebSearch { max_uses: None },
                HostedTool::WebSearch { max_uses: Some(5) },
            ],
            vec![
                HostedTool::WebSearch { max_uses: Some(5) },
                HostedTool::WebSearch { max_uses: None },
            ],
        ];
        let mut plans: Vec<ContextPlan> = Vec::new();
        for tools in &declarations {
            let plan = hosted_tools_planner(tools)
                .plan_turn(Some("stable"), &history(&["hello"]), &[])
                .unwrap()
                .plan;
            let repeated = hosted_tools_planner(tools)
                .plan_turn(Some("stable"), &history(&["hello"]), &[])
                .unwrap()
                .plan;
            assert_eq!(plan.fingerprint(), repeated.fingerprint());
            let cache = plan.cache_plan().unwrap();
            let identity = cache.cache_identity().unwrap();
            assert_eq!(
                cache.fingerprint(),
                repeated.cache_plan().unwrap().fingerprint()
            );
            assert_eq!(
                Some(identity),
                repeated.cache_plan().unwrap().cache_identity()
            );
            let mut wire = serde_json::to_value(identity).unwrap();
            if tools.is_empty() {
                // Legacy identities have no hosted declaration and retain
                // their original digest when the new field is absent.
                wire.as_object_mut().unwrap().remove("hosted_tools");
            }
            let decoded: CacheIdentity = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(&decoded, identity);
            wire["hosted_tools"] = serde_json::to_value(Fingerprint::of("tampered")).unwrap();
            assert!(serde_json::from_value::<CacheIdentity>(wire).is_err());
            for previous in &plans {
                let previous_cache = previous.cache_plan().unwrap();
                let previous_identity = previous_cache.cache_identity().unwrap();
                assert_ne!(plan.fingerprint(), previous.fingerprint());
                assert_ne!(cache.fingerprint(), previous_cache.fingerprint());
                assert_ne!(identity, previous_identity);
                assert!(!identity.comparable_with(previous_identity));
                // Local tool changes do not partition the provider's routing
                // key either: exact prompt content is hashed by the provider.
                assert_eq!(
                    identity.wire_cache_key(),
                    previous_identity.wire_cache_key()
                );
            }
            plans.push(plan);
        }
    }

    #[test]
    fn hosted_tools_stays_out_of_synthetic_maintenance_and_compaction_requests() {
        use agent_runtime_core::cancel::Cancellation;
        use agent_runtime_core::clock::{Deadline, Timestamp};
        use agent_runtime_core::ids::CacheOperationId;
        use agent_runtime_core::provider::{
            CacheAuthority, CacheOperationBudget, ProviderAttemptPurpose, ToolChoice,
        };

        use crate::cache::CacheOperationRequest;

        let planner = hosted_tools_planner(&[HostedTool::WebSearch { max_uses: Some(5) }]);
        let plan = planner
            .plan_turn(Some("stable"), &history(&["hello"]), &[])
            .unwrap()
            .plan;
        assert!(
            plan.plan_inputs()
                .revisions()
                .any(|(key, _)| key == "hosted_tools")
        );
        for purpose in [
            ProviderAttemptPurpose::CacheKeepalive,
            ProviderAttemptPurpose::CacheHandoffCheckpoint,
            ProviderAttemptPurpose::IdleCompaction,
        ] {
            let operation = CacheOperationRequest::from_plan(
                CacheOperationId::new("hosted-tools-maintenance"),
                &plan,
                purpose,
                CacheAuthority::new("host authority"),
                CacheOperationBudget::default(),
                Cancellation::new(),
                Deadline::at(Timestamp(60_000)),
            )
            .unwrap();
            assert!(operation.synthetic().request().hosted_tools.is_empty());
            assert_eq!(
                operation.synthetic().request().tool_choice,
                ToolChoice::None
            );
        }
    }

    #[test]
    fn same_producer_reasoning_keeps_context_and_cache_fingerprints() {
        let planner = planner(8_000);
        let own = vec![
            Message::user("first"),
            Message::assistant(vec![
                ContentPart::Reasoning {
                    text: "signed thought".into(),
                    redacted: false,
                    signature: Some("sig-1".into()),
                    producer: Some(planner.reasoning_producer()),
                },
                ContentPart::text("answer"),
            ]),
            Message::user("continue"),
        ];
        let mut legacy = own.clone();
        if let ContentPart::Reasoning { producer, .. } = &mut legacy[1].content[0] {
            *producer = None;
        }
        let own_plan = planner.plan_turn(None, &own, &[]).unwrap().plan;
        let legacy_plan = planner.plan_turn(None, &legacy, &[]).unwrap().plan;
        assert_eq!(own_plan.messages(), own);
        assert_eq!(legacy_plan.messages(), legacy);
        assert_eq!(own_plan.input_tokens(), legacy_plan.input_tokens());
        assert_eq!(own_plan.fingerprint(), legacy_plan.fingerprint());
        assert_eq!(
            own_plan.cache_plan().map(CachePlan::fingerprint),
            legacy_plan.cache_plan().map(CachePlan::fingerprint)
        );
    }

    #[test]
    fn foreign_reasoning_is_projected_before_context_and_cache_planning() {
        let planner = planner(8_000);
        let foreign = ReasoningProducer {
            provider: "foreign".into(),
            ..planner.reasoning_producer()
        };
        let canonical = vec![
            Message::user("first"),
            Message::assistant(vec![
                ContentPart::Reasoning {
                    text: "foreign thought that must not be counted".into(),
                    redacted: true,
                    signature: Some("foreign-signature".into()),
                    producer: Some(foreign),
                },
                ContentPart::text("answer"),
            ]),
            Message::user("continue"),
        ];
        let mut expected = canonical.clone();
        expected[1].content.remove(0);
        let projected = planner.plan_turn(None, &canonical, &[]).unwrap();
        let baseline = planner.plan_turn(None, &expected, &[]).unwrap();
        assert_eq!(projected.plan.messages(), expected);
        assert_eq!(projected.plan.input_tokens(), baseline.plan.input_tokens());
        assert_eq!(
            projected.manifest.context_fingerprint,
            baseline.manifest.context_fingerprint
        );
        assert_eq!(
            projected.manifest.cache_plan_fingerprint,
            baseline.manifest.cache_plan_fingerprint
        );
        assert_eq!(canonical[1].content.len(), 2);
    }

    #[test]
    fn unsigned_reasoning_is_shed_from_earlier_turns_and_kept_in_the_active_turn() {
        let planner = planner(8_000);
        let unsigned = |text: &str, producer: Option<ReasoningProducer>| ContentPart::Reasoning {
            text: text.into(),
            redacted: false,
            signature: None,
            producer,
        };
        let canonical = vec![
            Message::user("first"),
            Message::assistant(vec![
                unsigned("legacy thought", None),
                unsigned("own thought", Some(planner.reasoning_producer())),
                ContentPart::text("answer"),
            ]),
            Message::user("continue"),
            Message::assistant(vec![
                unsigned("active thought", Some(planner.reasoning_producer())),
                ContentPart::text("working"),
            ]),
        ];
        let mut expected = canonical.clone();
        expected[1].content.drain(..2);
        let planned = planner
            .plan_activated_turn_from(None, &canonical, &[], &[], 2, planner.revisions(), &[])
            .unwrap();
        assert_eq!(planned.plan.messages(), expected);
        assert_eq!(canonical[1].content.len(), 3);
        // The plan describes the shed request, not canonical history.
        let baseline = planner
            .plan_activated_turn_from(None, &expected, &[], &[], 2, planner.revisions(), &[])
            .unwrap();
        assert_eq!(planned.plan.input_tokens(), baseline.plan.input_tokens());
        assert_eq!(
            planned.manifest.context_fingerprint,
            baseline.manifest.context_fingerprint
        );
        // A view with no active turn is all earlier turns.
        let internal = planner
            .plan_internal_turn_from(
                None,
                &canonical,
                0,
                &[],
                &[],
                None,
                &[],
                planner.revisions(),
                &[],
            )
            .unwrap();
        let mut all_earlier = expected.clone();
        all_earlier[3].content.remove(0);
        assert_eq!(internal.plan.messages(), all_earlier);
    }

    #[test]
    fn a_new_turn_only_appends_when_the_endpoint_replays_prior_reasoning() {
        let planner = planner(8_000).with_prior_reasoning(true);
        let thought = |text: &str, producer: Option<ReasoningProducer>| ContentPart::Reasoning {
            text: text.into(),
            redacted: false,
            signature: None,
            producer,
        };
        let own = Some(planner.reasoning_producer());
        let mut history = vec![
            Message::user("first"),
            Message::assistant(vec![
                thought(" exact\nthought ", own.clone()),
                ContentPart::text("answer"),
            ]),
            Message::assistant(vec![
                thought("last thought", own),
                ContentPart::text("done"),
            ]),
        ];
        let plan = |history: &[Message], active| {
            planner
                .plan_activated_turn_from(None, history, &[], &[], active, planner.revisions(), &[])
                .unwrap()
                .plan
                .messages()
                .to_vec()
        };
        let sent = plan(&history, 0);
        assert_eq!(sent, history);
        history.push(Message::user("second"));
        let next = plan(&history, 3);
        assert_eq!(
            next[..sent.len()],
            sent,
            "a new turn must not rewrite history"
        );

        // Reasoning of unknown origin still stays inside its own turn.
        history[1].content[0] = thought("legacy thought", None);
        assert_eq!(
            plan(&history, 3)[1],
            Message::assistant(vec![ContentPart::text("answer")])
        );
    }

    #[test]
    fn an_unsigned_only_assistant_keeps_its_index_when_shed() {
        let canonical = vec![
            Message::user("first"),
            Message::assistant(vec![ContentPart::Reasoning {
                text: "thought".into(),
                redacted: false,
                signature: None,
                producer: None,
            }]),
            Message::user("continue"),
        ];
        // A wire that tolerates it receives the message empty, in place.
        let planner = planner(8_000);
        let planned = planner
            .plan_activated_turn_from(None, &canonical, &[], &[], 2, planner.revisions(), &[])
            .unwrap();
        assert_eq!(
            planned.plan.messages(),
            &[
                canonical[0].clone(),
                Message::assistant(vec![]),
                canonical[2].clone()
            ]
        );
        // A wire that requires assistant content never sees it.
        let strict = planner.with_nonempty_assistant_content(true);
        let planned = strict
            .plan_activated_turn_from(None, &canonical, &[], &[], 2, strict.revisions(), &[])
            .unwrap();
        assert_eq!(
            planned.plan.messages(),
            &[canonical[0].clone(), canonical[2].clone()]
        );
        let segments = planned.plan.segments();
        assert_eq!(segments[0].fragment.as_str(), "history:0");
        assert_eq!(segments[1].fragment.as_str(), "history:2");
    }

    #[test]
    fn omitting_foreign_only_assistants_preserves_history_indices_and_active_start() {
        let planner = planner(8_000).with_nonempty_assistant_content(true);
        let canonical = vec![
            Message::user("first"),
            Message::assistant(vec![ContentPart::Reasoning {
                text: "foreign thought".into(),
                redacted: true,
                signature: Some("foreign-signature".into()),
                producer: Some(ReasoningProducer {
                    provider: "foreign".into(),
                    ..planner.reasoning_producer()
                }),
            }]),
            Message::user("continue"),
        ];
        let planned = planner
            .plan_activated_turn_from(None, &canonical, &[], &[], 2, planner.revisions(), &[])
            .unwrap();
        assert_eq!(
            planned.plan.messages(),
            &[canonical[0].clone(), canonical[2].clone()]
        );
        let segments = planned.plan.segments();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].fragment.as_str(), "history:0");
        assert_eq!(segments[1].fragment.as_str(), "history:2");
        assert_eq!(segments[1].kind, FragmentKind::UserInput);
        assert_eq!(segments[1].cache_class, CacheClass::Ephemeral);
        let fork = planner.fork_session(&agent_runtime_core::ids::SessionId::new("fork"));
        assert_eq!(
            fork.plan_turn(None, &canonical, &[])
                .unwrap()
                .plan
                .messages(),
            planned.plan.messages()
        );
    }

    #[test]
    fn every_provider_request_is_derived_from_the_plan() {
        let planner = planner(8_000);
        let planned = planner
            .plan_turn(Some("be helpful"), &history(&["hello"]), &[])
            .expect("plan");

        let request = planned.plan.to_provider_request(ModelId::new("fake"));
        // Everything the request carries is represented in the plan's segments.
        assert_eq!(request.messages.len(), planned.plan.messages().len());
        assert_eq!(request.tools.len(), planned.plan.tools().len());
        assert!(planned.plan.input_tokens() > 0);
    }

    #[test]
    fn the_manifest_records_hashes_and_counts_but_never_content() {
        let planner = planner(8_000);
        let secret = "hunter2-super-secret-value";
        let planned = planner
            .plan_turn(Some("be helpful"), &history(&[secret]), &[])
            .expect("plan");

        let rendered = format!("{:?}", planned.manifest);
        assert!(
            !rendered.contains(secret),
            "a manifest must never carry fragment content"
        );
        assert!(!planned.manifest.segments.is_empty());
        assert!(planned.manifest.segments.iter().all(|s| s.tokens > 0));
    }

    #[test]
    fn a_turn_that_cannot_fit_fails_before_any_provider_call() {
        // A window far too small for even the required content.
        let planner = planner(80);
        let long = "x".repeat(4_000);
        let err = planner
            .plan_turn(Some(&long), &history(&["hello"]), &[])
            .expect_err("planning must fail rather than send an oversized request");
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn the_registry_and_activation_revisions_reach_the_plan_fingerprint() {
        let base = planner(8_000);
        let planned = base
            .plan_turn(Some("be helpful"), &history(&["hello"]), &[])
            .expect("plan");

        let mut revisions = RunRevisions::empty();
        revisions.activation = Fingerprint::of_fields(["different-activation"]);
        let other = RunPlanner::new(
            profile(8_000),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 64, 0),
            None,
            ProviderCacheCapability::none(RegistryRevision::new("cache-1"), "fake"),
            revisions,
        );
        let other_planned = other
            .plan_turn(Some("be helpful"), &history(&["hello"]), &[])
            .expect("plan");

        assert_ne!(
            planned.plan.fingerprint(),
            other_planned.plan.fingerprint(),
            "a changed activation epoch must change the context fingerprint"
        );
    }

    #[test]
    fn only_the_current_input_changing_preserves_the_stable_prefix() {
        let planner = planner(8_000);
        let tools = vec![ToolSchema {
            name: "read".into(),
            description: "reads a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }];

        let first = planner
            .plan_turn(Some("be helpful"), &history(&["hello"]), &tools)
            .expect("plan");
        let first_prefix = first
            .plan
            .cache_plan()
            .expect("cache plan")
            .preserved_prefix_len;
        planner.commit_cache_plan(first.plan.cache_plan().expect("cache plan"));

        let second = planner
            .plan_turn(
                Some("be helpful"),
                &history(&["hello", "something else"]),
                &tools,
            )
            .expect("plan");
        let second_plan = second.plan.cache_plan().expect("cache plan");
        planner.commit_cache_plan(second_plan);

        assert!(first_prefix > 0);
        assert_eq!(
            second_plan.preserved_prefix_len, first_prefix,
            "an appended user message must preserve everything before it, \
             committed history included"
        );

        // A message that *changes* rather than appends ends the preserved
        // prefix exactly at the instruction and schema run before it.
        let replaced = planner
            .plan_turn(
                Some("be helpful"),
                &history(&["hello", "rewritten"]),
                &tools,
            )
            .expect("plan");
        let replaced_plan = replaced.plan.cache_plan().expect("cache plan");
        assert_eq!(
            replaced_plan.preserved_prefix_len, second_plan.declared_stable_prefix_len,
            "replacing the newest message must preserve the prefix sealed by the prior request"
        );
    }

    #[test]
    fn planning_without_a_provider_commit_does_not_create_a_predecessor() {
        let planner = RunPlanner::new(
            profile(8_000),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 64, 0),
            None,
            ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        )
        .with_cache_endpoint_identity(CacheEndpointIdentity::from_opaque(
            "test-endpoint",
            RegistryRevision::new("endpoint-1"),
        ));
        let first = planner
            .plan_turn(Some("stable"), &history(&["first"]), &[])
            .unwrap();
        let second = planner
            .plan_turn(Some("stable"), &history(&["second"]), &[])
            .unwrap();
        assert_eq!(
            first.plan.cache_plan().unwrap().expected_read_tokens(),
            None
        );
        assert_eq!(
            second.plan.cache_plan().unwrap().expected_read_tokens(),
            None,
            "a preflight-only plan must not become the next request's baseline"
        );

        planner.commit_cache_plan(first.plan.cache_plan().expect("cache plan"));
        let committed = planner
            .plan_turn(Some("stable"), &history(&["third"]), &[])
            .unwrap();
        let committed_cache = committed.plan.cache_plan().unwrap();
        assert_eq!(
            committed_cache.expected_read_tokens(),
            Some(u64::from(committed_cache.preserved_prefix_tokens))
        );
        assert!(committed_cache.expected_read_tokens().unwrap() > 0);
    }

    #[test]
    fn retiring_cache_baseline_clears_comparison_and_maintenance_plan() {
        let planner = planner(8_000);
        let first = planner
            .plan_turn(Some("stable"), &history(&["first"]), &[])
            .unwrap();
        planner.commit_provider_plan(&first.plan);
        assert!(planner.persisted_previous_cache().is_some());
        assert!(planner.last_committed_plan().is_some());

        planner.retire_cache_baseline();

        assert!(planner.persisted_previous_cache().is_none());
        assert!(planner.last_committed_plan().is_none());
    }

    #[test]
    fn previous_cache_round_trips_as_redaction_safe_session_state() {
        let original = planner(8_000);
        let first = original
            .plan_turn(Some("stable-a"), &history(&["first"]), &[])
            .unwrap();
        original.commit_cache_plan(first.plan.cache_plan().expect("cache plan"));
        let persisted = original
            .persisted_previous_cache()
            .expect("a completed plan creates cache state");
        assert_eq!(
            persisted.sensitivity,
            SessionStateSensitivity::RedactionSafe
        );

        let resumed = planner(8_000);
        resumed.restore_previous_cache(&persisted).unwrap();
        let resumed_plan = resumed
            .plan_turn(Some("stable-b"), &history(&["second"]), &[])
            .unwrap();
        let fresh_plan = planner(8_000)
            .plan_turn(Some("stable-b"), &history(&["second"]), &[])
            .unwrap();
        assert!(original.request_divergence(&first.plan).is_some());
        assert!(
            planner(8_000)
                .request_divergence(&fresh_plan.plan)
                .is_none()
        );
        let report = resumed.request_divergence(&resumed_plan.plan).unwrap();
        assert_eq!(
            report.change_kind,
            agent_runtime_core::event::RequestChangeKind::Changed
        );
        assert_eq!(
            report.previous_fragment_kind.as_deref(),
            Some("system_instruction")
        );
        assert_eq!(report.previous_segment_count, first.plan.segments().len());
        assert_eq!(
            resumed_plan.plan.cache_plan().unwrap().preserved_prefix_len,
            0,
            "a changed stable prefix must be compared with the restored prior plan"
        );
        assert!(
            fresh_plan.plan.cache_plan().unwrap().preserved_prefix_len > 0,
            "without prior state, the declared stable prefix is the baseline"
        );
    }

    #[test]
    fn valid_previous_cache_from_another_model_profile_is_rebased() {
        let original = planner(8_000);
        let first = original
            .plan_turn(Some("stable-a"), &history(&["first"]), &[])
            .unwrap();
        original.commit_cache_plan(first.plan.cache_plan().expect("cache plan"));
        let persisted = original
            .persisted_previous_cache()
            .expect("a completed plan creates cache state");

        let switched = planner(4_000);
        assert_eq!(
            switched.restore_previous_cache(&persisted).unwrap(),
            PreviousCacheRestore::Rebased
        );
        assert!(
            switched.persisted_previous_cache().is_none(),
            "an incompatible optimization baseline must not enter the new session"
        );
    }

    #[test]
    fn malformed_or_unknown_previous_cache_state_still_fails_closed() {
        let planner = planner(8_000);
        let malformed = VersionedSessionState::new(
            RegistryRevision::new(PREVIOUS_CACHE_STATE_REVISION),
            serde_json::json!({"not": "a cache plan"}),
        );
        assert!(
            planner
                .restore_previous_cache(&malformed)
                .unwrap_err()
                .contains("malformed")
        );

        let unknown = VersionedSessionState::new(
            RegistryRevision::new("previous-cache-state-unknown"),
            serde_json::Value::Null,
        );
        assert!(
            planner
                .restore_previous_cache(&unknown)
                .unwrap_err()
                .contains("incompatible")
        );
    }

    #[test]
    fn tool_results_are_accounted_separately_from_the_current_user_input() {
        let call_id = ToolCallId::new("call-1");
        let history = vec![
            Message::user("an earlier turn"),
            Message::text(Role::Assistant, "an earlier answer"),
            Message::user("now inspect the file"),
            Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                id: call_id.clone(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "src/lib.rs"}),
            })]),
            Message::tool_result(ToolResultBlock {
                call_id,
                name: "read".into(),
                content: vec![ContentPart::text("large tool output ".repeat(200))],
                is_error: false,
            }),
        ];

        let planned = planner(16_000)
            .plan_turn(None, &history, &[])
            .expect("a tool-follow-up plan");
        let kind_of = |id: &str| {
            planned
                .plan
                .segments()
                .iter()
                .find(|segment| segment.fragment.as_str() == id)
                .map(|segment| segment.kind)
                .expect("a history segment")
        };
        assert_eq!(kind_of("history:0"), FragmentKind::History);
        assert_eq!(kind_of("history:2"), FragmentKind::UserInput);
        assert_eq!(kind_of("history:4"), FragmentKind::ToolResult);

        let user_tokens = planned
            .plan
            .segments()
            .iter()
            .filter(|segment| segment.kind == FragmentKind::UserInput)
            .map(|segment| segment.tokens)
            .sum::<u32>();
        let tool_tokens = planned
            .plan
            .segments()
            .iter()
            .filter(|segment| segment.kind == FragmentKind::ToolResult)
            .map(|segment| segment.tokens)
            .sum::<u32>();
        assert!(user_tokens > 0);
        assert!(
            tool_tokens > user_tokens,
            "large tool output should be visible in tool-result accounting"
        );
    }

    fn parallel_exchange_history(with_later_user: bool, result_text: &str) -> Vec<Message> {
        let call_a = ToolCallId::new("call-a");
        let call_b = ToolCallId::new("call-b");
        let mut history = vec![
            Message::user("inspect both"),
            Message::assistant(vec![
                ContentPart::ToolCall(ToolCall {
                    id: call_a.clone(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                }),
                ContentPart::ToolCall(ToolCall {
                    id: call_b.clone(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "b.rs"}),
                }),
            ]),
            Message::tool_result(ToolResultBlock {
                call_id: call_a,
                name: "read".into(),
                content: vec![ContentPart::text(result_text)],
                is_error: false,
            }),
            Message::tool_result(ToolResultBlock {
                call_id: call_b,
                name: "read".into(),
                content: vec![ContentPart::text(result_text)],
                is_error: false,
            }),
            Message::text(Role::Assistant, "both inspected"),
        ];
        if with_later_user {
            history.push(Message::user("now answer something else"));
        }
        history
    }

    #[test]
    fn parallel_tool_calls_and_results_form_one_atomic_exchange() {
        let history = parallel_exchange_history(true, &"x".repeat(2_000));
        let exchanges = extract_tool_exchanges(&history);
        assert_eq!(exchanges.len(), 1);
        assert_eq!(
            exchanges[0].exchange.call_ids,
            BTreeSet::from([ToolCallId::new("call-a"), ToolCallId::new("call-b"),])
        );
        assert_eq!(exchanges[0].exchange.results.len(), 2);

        let planner = planner(16_000);
        let fragments = planner.fragments(None, &history, 0, &[], &[], Some(5));
        let assistant = fragments
            .iter()
            .find(|fragment| fragment.id.as_str() == "history:1")
            .unwrap();
        assert_eq!(
            assistant.pairing_ids(),
            BTreeSet::from([ToolCallId::new("call-a"), ToolCallId::new("call-b"),])
        );
        assert_eq!(
            fragments[0].conversation_group,
            fragments[4].conversation_group
        );

        let old_group = ConversationGroupId::new("turn:0");
        let old_ids = fragments
            .iter()
            .filter(|fragment| fragment.conversation_group.as_ref() == Some(&old_group))
            .map(|fragment| fragment.id.clone())
            .collect::<BTreeSet<_>>();
        let compactor = StructuralCompactor::new(CompactionPolicy::new(
            RegistryRevision::new("atomic-1"),
            1,
            1,
        ));
        let compacted = compactor
            .maybe_compact(&fragments, &CharRatioSizer::default())
            .unwrap();
        let retained = compacted
            .fragments
            .iter()
            .filter(|fragment| old_ids.contains(&fragment.id))
            .count();
        assert!(
            retained == 0 || retained == old_ids.len(),
            "a parallel exchange is retained or removed as one unit"
        );
        assert_eq!(
            retained,
            old_ids.len(),
            "structural compaction must retain the complete old exchange when it has no \
             semantic replacement"
        );
        assert!(
            compacted.outcome.summarized.is_empty(),
            "the network-free structural compactor never fabricates summaries"
        );
    }

    #[test]
    fn current_turn_continuation_is_never_compacted() {
        let history = parallel_exchange_history(false, &"x".repeat(4_000));
        let planner = planner(16_000);
        let fragments = planner.fragments(None, &history, 0, &[], &[], Some(0));
        assert!(fragments.iter().all(ContextFragment::is_required));

        let compactor = StructuralCompactor::new(CompactionPolicy::new(
            RegistryRevision::new("current-turn-1"),
            1,
            1,
        ));
        let compacted = compactor
            .maybe_compact(&fragments, &CharRatioSizer::default())
            .unwrap();
        assert_eq!(compacted.fragments, fragments);
        assert!(compacted.outcome.is_noop());
    }

    #[test]
    fn two_sessions_do_not_share_cache_or_compaction_state() {
        let template = planner(8_000);
        let session_a = template.fork_session(&agent_runtime_core::ids::SessionId::new("a"));
        let session_b = template.fork_session(&agent_runtime_core::ids::SessionId::new("b"));

        let first_a = session_a
            .plan_turn(Some("alpha instructions"), &history(&["a"]), &[])
            .unwrap();
        session_a.commit_cache_plan(first_a.plan.cache_plan().expect("cache plan"));
        let changed_a = session_a
            .plan_turn(Some("changed instructions"), &history(&["a2"]), &[])
            .unwrap();
        assert_eq!(
            changed_a.plan.cache_plan().unwrap().preserved_prefix_len,
            0,
            "session A observes its own changed stable prefix"
        );

        let first_b = session_b
            .plan_turn(Some("beta instructions"), &history(&["b"]), &[])
            .unwrap();
        let first_b_cache = first_b.plan.cache_plan().unwrap();
        assert_eq!(
            first_b_cache.preserved_prefix_len, first_b_cache.declared_stable_prefix_len,
            "session B's first plan must not compare against session A"
        );
        assert!(first_a.plan.compaction_outcome().is_noop());
        assert!(first_b.plan.compaction_outcome().is_noop());
    }

    #[test]
    fn non_compacted_plan_does_not_reuse_prior_compaction_outcome() {
        let planner = RunPlanner::new(
            profile(800),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 64, 0),
            Some(StructuralCompactor::new(CompactionPolicy::new(
                RegistryRevision::new("compact-1"),
                200,
                100,
            ))),
            ProviderCacheCapability::none(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        );
        let large_history = vec![
            Message::user("old"),
            Message::text(Role::Assistant, "x".repeat(8_000)),
            Message::user("current"),
        ];
        let compacted = planner.plan_turn(None, &large_history, &[]).unwrap();
        assert!(!compacted.plan.compaction_outcome().is_noop());

        let fitting = planner.plan_turn(None, &history(&["short"]), &[]).unwrap();
        assert!(
            fitting.plan.compaction_outcome().is_noop(),
            "a fitting request has no compaction outcome of its own"
        );
    }

    #[test]
    fn lossless_provenance_maps_into_the_redaction_safe_manifest_record() {
        let lossless = LosslessSummaryProvenance {
            timeline_id: "timeline-a".into(),
            node_id: "node-a".into(),
            dag_revision: 2,
            node_revision: 1,
            authorization_revision: RegistryRevision::new("binding-1"),
            store_revision: RegistryRevision::new("store-1"),
            store_view_revision: RegistryRevision::new("view-1"),
            source_range_start: 0,
            source_range_end: 0,
            covered_count: 1,
            source_tokens: 40,
            token_count: 12,
            source_fingerprint: Fingerprint::of("source"),
            policy_revision: RegistryRevision::new("policy-1"),
            algorithm_revision: RegistryRevision::new("algorithm-1"),
            sizer_revision: RegistryRevision::new("sizer-1"),
            summary_revision: RegistryRevision::new("summary-1"),
            classification: agent_runtime_context::compaction::LosslessSummaryClassification::new(
                Sensitivity::Internal,
                agent_runtime_registry::TrustClass::UserContent,
            ),
            producer: ContextLosslessSummaryProducer::Deterministic {
                algorithm_revision: RegistryRevision::new("algorithm-1"),
            },
            child_node_ids: Vec::new(),
            operation_id: Some("operation-a".into()),
            operation_fingerprint: Some(Fingerprint::of("operation-a")),
        };
        let provenance = SummaryProvenance {
            summary: agent_runtime_context::FragmentId::new("summary-a"),
            covers: vec![agent_runtime_context::FragmentId::new("history:0")],
            policy_revision: RegistryRevision::new("policy-1"),
            source_artifact: None,
            model_purpose: None,
            model_revision: None,
            sensitivity: Some(Sensitivity::Internal),
            lossless: Some(lossless),
        };

        let record = map_lossless_summary(&provenance, provenance.lossless.as_ref().unwrap());
        assert_eq!(record.timeline_id, "timeline-a");
        assert_eq!(record.node_id, "node-a");
        assert_eq!(record.policy_revision, RegistryRevision::new("policy-1"));
        assert!(matches!(
            record.producer,
            LosslessSummaryProducer::Deterministic { .. }
        ));
    }

    #[test]
    fn model_lossless_provenance_preserves_replay_metadata_and_round_trips_safely() {
        let classification = agent_runtime_context::compaction::LosslessSummaryClassification::new(
            Sensitivity::Sensitive,
            agent_runtime_registry::TrustClass::ToolOutput,
        )
        .with_guard_revisions(["guard-a", "guard-b"])
        .with_transformation_revisions(["transform-a", "transform-b"]);
        let lossless = LosslessSummaryProvenance {
            timeline_id: "timeline-model".into(),
            node_id: "node-model".into(),
            dag_revision: 8,
            node_revision: 7,
            authorization_revision: RegistryRevision::new("binding-model-1"),
            store_revision: RegistryRevision::new("store-model-1"),
            store_view_revision: RegistryRevision::new("view-model-1"),
            source_range_start: 4,
            source_range_end: 5,
            covered_count: 2,
            source_tokens: 80,
            token_count: 24,
            source_fingerprint: Fingerprint::of("model-source"),
            policy_revision: RegistryRevision::new("policy-model-1"),
            algorithm_revision: RegistryRevision::new("algorithm-model-1"),
            sizer_revision: RegistryRevision::new("sizer-model-1"),
            summary_revision: RegistryRevision::new("summary-model-1"),
            classification,
            producer: ContextLosslessSummaryProducer::Model {
                model_id: "summary-model".into(),
                model_revision: RegistryRevision::new("summary-model-rev-1"),
                purpose: "context.semantic_summary".into(),
                escalation_level: 2,
            },
            child_node_ids: vec!["child-a".into(), "child-b".into()],
            operation_id: Some("operation-model".into()),
            operation_fingerprint: Some(Fingerprint::of("operation-model")),
        };
        let provenance = SummaryProvenance {
            summary: agent_runtime_context::FragmentId::new("summary:model"),
            covers: vec![
                agent_runtime_context::FragmentId::new("history:4"),
                agent_runtime_context::FragmentId::new("history:5"),
            ],
            policy_revision: RegistryRevision::new("policy-model-1"),
            source_artifact: None,
            model_purpose: Some("context.semantic_summary".into()),
            model_revision: Some(RegistryRevision::new("summary-model-rev-1")),
            sensitivity: Some(Sensitivity::Sensitive),
            lossless: Some(lossless),
        };

        provenance
            .validate_for_projection()
            .expect("model provenance is valid");
        let record = map_lossless_summary(&provenance, provenance.lossless.as_ref().unwrap());

        assert_eq!(record.timeline_id, "timeline-model");
        assert_eq!(record.node_id, "node-model");
        assert_eq!(record.source_range_start, 4);
        assert_eq!(record.source_range_end, 5);
        assert_eq!(record.covered_count, 2);
        assert_eq!(record.authorization_revision.as_str(), "binding-model-1");
        assert_eq!(record.store_revision.as_str(), "store-model-1");
        assert_eq!(record.store_view_revision.as_str(), "view-model-1");
        assert_eq!(
            record.child_node_ids,
            vec!["child-a".to_owned(), "child-b".to_owned()]
        );
        assert_eq!(record.operation_id.as_deref(), Some("operation-model"));
        assert_eq!(
            record.operation_fingerprint,
            Some(Fingerprint::of("operation-model"))
        );
        assert_eq!(record.classification.guard_revision, None);
        assert_eq!(
            record.classification.guard_revisions,
            std::collections::BTreeSet::from(["guard-a".into(), "guard-b".into()])
        );
        assert_eq!(record.classification.transformation_revision, None);
        assert_eq!(
            record.classification.transformation_revisions,
            std::collections::BTreeSet::from(["transform-a".into(), "transform-b".into()])
        );
        assert!(matches!(
            &record.producer,
            LosslessSummaryProducer::Model {
                model_id,
                model_revision,
                purpose,
                escalation_level,
            } if model_id == "summary-model"
                && model_revision.as_str() == "summary-model-rev-1"
                && purpose == "context.semantic_summary"
                && *escalation_level == 2
        ));
        record.validate().expect("mapped record is valid");

        let json = serde_json::to_string(&record).expect("lossless record serializes");
        assert!(!json.contains("summary body"));
        assert!(!json.contains("source body"));
        let restored: LosslessSummaryRecord =
            serde_json::from_str(&json).expect("lossless record deserializes");
        assert_eq!(restored, record);
        assert_eq!(restored.fingerprint(), record.fingerprint());
    }

    #[test]
    fn single_turn_multi_step_loop_compacts_older_exchanges_while_preserving_steer_and_tail() {
        let mut history = vec![Message::user("implement the feature")];
        for step in 0..10usize {
            if step == 4 {
                history.push(Message::user("mid-turn steer: also handle edge case X"));
            }
            let call_id = ToolCallId::new(format!("call-{step}"));
            history.push(Message::assistant(vec![
                ContentPart::Reasoning {
                    text: format!("step-{step}-thinking: {}", "t".repeat(1_200)),
                    redacted: false,
                    signature: None,
                    producer: None,
                },
                ContentPart::ToolCall(ToolCall {
                    id: call_id.clone(),
                    name: "read".into(),
                    arguments: serde_json::json!({"step": step}),
                }),
            ]));
            history.push(Message::tool_result(ToolResultBlock {
                call_id,
                name: "read".into(),
                content: vec![ContentPart::text(format!(
                    "step-{step}-output: {}",
                    "o".repeat(1_600)
                ))],
                is_error: false,
            }));
        }
        let original_history = history.clone();

        // Tight budget: fits required UserInput + steer + last 2 exchanges + bounded older exchanges,
        // but far smaller than the uncompacted ~10-step reasoning + tool outputs.
        let compacting_planner = RunPlanner::new(
            profile(3_200),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 200, 0),
            Some(StructuralCompactor::new(CompactionPolicy::new(
                RegistryRevision::new("compact-intra-1"),
                2_400,
                2_000,
            ))),
            ProviderCacheCapability::none(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        );

        let fragments =
            compacting_planner.fragments(Some("system"), &history, 0, &[], &[], Some(0));
        let by_id = |id: &str| {
            fragments
                .iter()
                .find(|f| f.id.as_str() == id)
                .unwrap_or_else(|| panic!("missing fragment {id}"))
        };

        // UserInput and mid-turn steer remain Required.
        assert!(by_id("history:0").is_required());
        assert_eq!(by_id("history:0").kind, FragmentKind::UserInput);
        // Step 0..3 -> indices 1..=8 (4 exchanges), steer is at index 9.
        assert!(by_id("history:9").is_required());
        // Older completed exchanges (first 8 of 10) are Optional, Ephemeral, in own exchange groups.
        assert!(!by_id("history:1").is_required());
        assert!(!by_id("history:2").is_required());
        assert_eq!(by_id("history:1").cache_class, CacheClass::Ephemeral);
        assert_eq!(by_id("history:2").cache_class, CacheClass::Ephemeral);
        assert_eq!(
            by_id("history:1").conversation_group,
            Some(ConversationGroupId::new("turn:0:exchange:1"))
        );
        assert_eq!(
            by_id("history:2").conversation_group,
            Some(ConversationGroupId::new("turn:0:exchange:1"))
        );
        // Last 2 exchanges (steps 8 and 9 -> indices 18,19 and 20,21) remain Required.
        for idx in [18, 19, 20, 21] {
            let frag = by_id(&format!("history:{idx}"));
            assert!(
                frag.is_required(),
                "recent exchange history:{idx} must be Required"
            );
        }

        let planned = compacting_planner
            .plan_activated_turn_from(
                Some("system"),
                &history,
                &[],
                &[],
                0,
                compacting_planner.revisions(),
                &[],
            )
            .expect("intra-turn compaction should bring 10-step single turn within budget");

        assert!(planned.plan.input_tokens() <= 3_000);
        assert!(!planned.plan.compaction_outcome().bounded.is_empty());
        assert!(planned.plan.compaction_outcome().evicted.is_empty());

        // UserInput, mid-turn steer, and the last 2 exchanges remain verbatim.
        let planned_messages = planned.plan.messages();
        assert!(planned_messages.contains(&original_history[0]));
        assert!(planned_messages.contains(&original_history[9]));
        for idx in [18, 19, 20, 21] {
            assert!(
                planned_messages.contains(&original_history[idx]),
                "recent exchange message {idx} must survive verbatim"
            );
        }
        // Canonical history passed in was never mutated.
        assert_eq!(history, original_history);
    }

    #[test]
    fn single_turn_tool_call_argument_overflow_evicts_oldest_parallel_exchange_atomically() {
        let mut history = vec![Message::user("write several large files")];

        // Exchange 0: parallel tool calls with huge ToolCall.arguments.
        let c0a = ToolCallId::new("c0a");
        let c0b = ToolCallId::new("c0b");
        history.push(Message::assistant(vec![
            ContentPart::ToolCall(ToolCall {
                id: c0a.clone(),
                name: "write_file".into(),
                arguments: serde_json::json!({"path": "a.rs", "body": "a".repeat(2_000)}),
            }),
            ContentPart::ToolCall(ToolCall {
                id: c0b.clone(),
                name: "write_file".into(),
                arguments: serde_json::json!({"path": "b.rs", "body": "b".repeat(2_000)}),
            }),
        ]));
        history.push(Message::tool_result(ToolResultBlock {
            call_id: c0a,
            name: "write_file".into(),
            content: vec![ContentPart::text("ok a")],
            is_error: false,
        }));
        history.push(Message::tool_result(ToolResultBlock {
            call_id: c0b,
            name: "write_file".into(),
            content: vec![ContentPart::text("ok b")],
            is_error: false,
        }));

        // Exchanges 1..=3: compact exchanges (1 older optional, 2 recent required).
        for step in 1..=3usize {
            let cid = ToolCallId::new(format!("c{step}"));
            history.push(Message::assistant(vec![ContentPart::ToolCall(ToolCall {
                id: cid.clone(),
                name: "read".into(),
                arguments: serde_json::json!({"step": step}),
            })]));
            history.push(Message::tool_result(ToolResultBlock {
                call_id: cid,
                name: "read".into(),
                content: vec![ContentPart::text("small")],
                is_error: false,
            }));
        }

        // Budget easily fits UserInput + exchanges 1..=3, cannot fit exchange 0's 4000-char args.
        let compacting_planner = RunPlanner::new(
            profile(600),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 100, 0),
            Some(StructuralCompactor::new(CompactionPolicy::new(
                RegistryRevision::new("compact-evict-1"),
                400,
                300,
            ))),
            ProviderCacheCapability::none(RegistryRevision::new("cache-1"), "fake"),
            RunRevisions::empty(),
        );

        let planned = compacting_planner
            .plan_activated_turn_from(
                Some("system"),
                &history,
                &[],
                &[],
                0,
                compacting_planner.revisions(),
                &[],
            )
            .expect("Stage 4 should evict the oldest parallel exchange atomically");

        assert!(planned.plan.input_tokens() <= 500);
        let evicted = &planned.plan.compaction_outcome().evicted;
        assert_eq!(
            evicted,
            &vec![
                agent_runtime_context::FragmentId::new("history:1"),
                agent_runtime_context::FragmentId::new("history:2"),
                agent_runtime_context::FragmentId::new("history:3"),
            ]
        );
        // UserInput and exchanges 1..=3 survive intact.
        let segments: BTreeSet<&str> = planned
            .plan
            .segments()
            .iter()
            .map(|s| s.fragment.as_str())
            .collect();
        assert!(segments.contains("history:0"));
        assert!(segments.contains("history:4"));
        assert!(segments.contains("history:5"));
        assert!(segments.contains("history:6"));
        assert!(segments.contains("history:7"));
        assert!(segments.contains("history:8"));
        assert!(segments.contains("history:9"));
    }

    fn in_place_planner(placement: TrailingSystemPlacement) -> RunPlanner {
        use agent_runtime_core::provider::{
            CacheEvidenceCapabilities, ProviderCacheBehavior, ProviderCacheContract,
        };
        RunPlanner::new(
            profile(64_000),
            "fake",
            Arc::new(CharRatioSizer::default()),
            ContextPolicy::new(RegistryRevision::new("ctx-1"), 64, 0),
            None,
            ProviderCacheCapability::from_contract(
                RegistryRevision::new("cache-1"),
                "fake",
                ProviderCacheContract {
                    behavior: ProviderCacheBehavior::ExplicitBreakpoint { max_breakpoints: 4 },
                    evidence: CacheEvidenceCapabilities {
                        stream: true,
                        ..Default::default()
                    },
                    trailing_system: placement,
                    ..ProviderCacheContract::default()
                },
            ),
            RunRevisions::empty(),
        )
    }

    fn note(text: &str) -> ContextFragment {
        ContextFragment::new(
            "smith.budget-notice",
            FragmentKind::Continuation,
            FragmentSource::Host,
            RegistryRevision::from_content(text),
            FragmentContent::Text(text.to_owned()),
        )
        .with_position(ContextPosition::new(ContextLane::TailContext, 0))
        .with_cache_class(CacheClass::Ephemeral)
        .with_sensitivity(Sensitivity::Public)
    }

    fn exchange(history: &mut Vec<Message>, step: usize) {
        let id = ToolCallId::new(format!("call-{step}"));
        history.push(Message::assistant(vec![ContentPart::ToolCall(ToolCall {
            id: id.clone(),
            name: "read".into(),
            arguments: serde_json::json!({"path": format!("{step}.rs")}),
        })]));
        history.push(Message::tool_result(ToolResultBlock {
            call_id: id,
            name: "read".into(),
            content: vec![ContentPart::text(format!("contents {step}"))],
            is_error: false,
        }));
    }

    /// Plans one request and commits it as crossing the provider boundary.
    fn send(planner: &RunPlanner, history: &[Message], notes: &[ContextFragment]) -> Vec<Message> {
        let planned = planner
            .plan_activated_turn_from(None, history, &[], notes, 0, &RunRevisions::empty(), &[])
            .unwrap();
        planner.commit_provider_plan(&planned.plan);
        planned.plan.messages().to_vec()
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|message| match message.role {
                Role::System => format!("system: {}", message.joined_text()),
                Role::User => format!("user: {}", message.joined_text()),
                Role::Assistant => "assistant".to_owned(),
                Role::Tool => "tool".to_owned(),
            })
            .collect()
    }

    #[test]
    fn a_sent_note_stays_where_it_was_sent() {
        let planner = in_place_planner(TrailingSystemPlacement::InPlace);
        let mut history = vec![Message::user("fix the bug")];
        let first = send(&planner, &history, &[note("2,000 tokens left")]);
        assert_eq!(
            texts(&first),
            vec!["user: fix the bug", "system: 2,000 tokens left"]
        );

        exchange(&mut history, 0);
        // Unchanged: carried by the copy in place, not repeated at the end.
        let second = send(&planner, &history, &[note("2,000 tokens left")]);
        assert_eq!(
            texts(&second),
            vec![
                "user: fix the bug",
                "system: 2,000 tokens left",
                "assistant",
                "tool"
            ]
        );
        assert_eq!(&second[..2], &first[..]);

        exchange(&mut history, 1);
        // Changed: the earlier copy stays, the new text closes the request.
        let third = send(&planner, &history, &[note("1,200 tokens left")]);
        assert_eq!(
            texts(&third),
            vec![
                "user: fix the bug",
                "system: 2,000 tokens left",
                "assistant",
                "tool",
                "assistant",
                "tool",
                "system: 1,200 tokens left",
            ]
        );
        assert_eq!(&third[..4], &second[..]);

        exchange(&mut history, 2);
        let fourth = send(&planner, &history, &[]);
        assert_eq!(&fourth[..7], &third[..], "every sent copy stays in place");
        assert_eq!(fourth.len(), 9);
    }

    #[test]
    fn a_note_from_a_request_without_a_response_is_not_kept() {
        let planner = in_place_planner(TrailingSystemPlacement::InPlace);
        let mut history = vec![Message::user("fix the bug")];
        send(&planner, &history, &[note("failed attempt")]);
        // The attempt failed; the retry sends a different note.
        let retry = send(&planner, &history, &[note("retry")]);
        assert_eq!(texts(&retry), vec!["user: fix the bug", "system: retry"]);
        exchange(&mut history, 0);
        let next = send(&planner, &history, &[]);
        assert_eq!(
            texts(&next),
            vec!["user: fix the bug", "system: retry", "assistant", "tool"]
        );
    }

    #[test]
    fn a_note_whose_response_changed_is_dropped() {
        let planner = in_place_planner(TrailingSystemPlacement::InPlace);
        let mut history = vec![Message::user("fix the bug")];
        send(&planner, &history, &[note("2,000 tokens left")]);
        exchange(&mut history, 0);
        send(&planner, &history, &[]);
        // History was rewound and regrown with a different response.
        history.truncate(1);
        exchange(&mut history, 9);
        let rewritten = send(&planner, &history, &[]);
        assert_eq!(
            texts(&rewritten),
            vec!["user: fix the bug", "assistant", "tool"]
        );
    }

    #[test]
    fn the_ledger_survives_resume() {
        let planner = in_place_planner(TrailingSystemPlacement::InPlace);
        let mut history = vec![Message::user("fix the bug")];
        send(&planner, &history, &[note("2,000 tokens left")]);
        exchange(&mut history, 0);
        let persisted = planner.persisted_sent_notes().expect("a pending note");
        assert_eq!(
            persisted.sensitivity,
            SessionStateSensitivity::RedactionSafe,
            "only public notes are kept"
        );

        let resumed = in_place_planner(TrailingSystemPlacement::InPlace)
            .fork_session(&agent_runtime_core::ids::SessionId::new("resumed"));
        assert!(resumed.restore_sent_notes(&persisted));
        let next = send(&resumed, &history, &[]);
        assert_eq!(
            texts(&next),
            vec![
                "user: fix the bug",
                "system: 2,000 tokens left",
                "assistant",
                "tool"
            ]
        );

        let unknown = VersionedSessionState::new(
            RegistryRevision::new("sent-notes-state-999"),
            serde_json::json!({}),
        );
        assert!(!resumed.restore_sent_notes(&unknown));
    }

    #[test]
    fn a_closing_run_with_a_note_that_is_not_public_is_not_kept() {
        let planner = in_place_planner(TrailingSystemPlacement::InPlace);
        let mut history = vec![Message::user("fix the bug")];
        let progress = ContextFragment::new(
            "harness:goal-progress",
            FragmentKind::Continuation,
            FragmentSource::Host,
            RegistryRevision::new("progress-1"),
            FragmentContent::Text("<goal_progress>{}</goal_progress>".into()),
        )
        .with_position(ContextPosition::new(ContextLane::TailContext, 1))
        .with_cache_class(CacheClass::NoCache)
        .with_sensitivity(Sensitivity::Sensitive);
        let first = send(
            &planner,
            &history,
            &[note("2,000 tokens left"), progress.clone()],
        );
        assert_eq!(first.len(), 3, "both notes close the first request");
        exchange(&mut history, 0);
        // Neither note is kept: keeping only the public one would change the
        // bytes at the place the run was read.
        let next = send(&planner, &history, &[note("2,000 tokens left"), progress]);
        assert_eq!(
            texts(&next)[..3],
            ["user: fix the bug", "assistant", "tool"]
        );
        assert!(planner.persisted_sent_notes().is_none());
    }

    #[test]
    fn a_hoisting_provider_keeps_no_ledger() {
        let planner = in_place_planner(TrailingSystemPlacement::Hoisted);
        let mut history = vec![Message::user("fix the bug")];
        send(&planner, &history, &[note("2,000 tokens left")]);
        exchange(&mut history, 0);
        let next = send(&planner, &history, &[note("2,000 tokens left")]);
        assert_eq!(
            texts(&next),
            vec![
                "user: fix the bug",
                "assistant",
                "tool",
                "system: 2,000 tokens left"
            ]
        );
        assert!(planner.persisted_sent_notes().is_none());
    }
}
