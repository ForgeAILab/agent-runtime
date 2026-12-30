//! `ContextPlanner`: the exclusive path from fragments to an immutable plan.
//!
//! This is where the "Authoritative immutable context plan" and "Complete
//! preflight accounting" requirements actually get enforced: fragments are
//! sorted into canonical order regardless of contribution order,
//! tool-call/result pairing is validated, instruction text is merged into
//! wire messages, everything is sized, and the result is checked against the
//! model's input budget — and against the narrower capability sub-budget —
//! before anything is handed back to a caller. Nothing here performs network
//! I/O, and nothing here mutates a plan once built.
//!
//! # Where compaction plugs in
//!
//! `agent-runtime-context` does not implement semantic compaction (task
//! 6.x owns that). The seam is [`Compactor`]: an optional trait object
//! attached via [`ContextPlanner::with_compactor`]. When a plan is over
//! budget *and* the required-only subset of fragments would fit — meaning
//! optional content is what pushed it over — the planner calls the attached
//! compactor exactly once with the offending fragments and the report that
//! explains why. If the compactor returns a replacement set, planning
//! retries with it; if it returns `None`, or none is attached, planning fails
//! with the original [`BudgetReport`] attached to the error. When required
//! content alone does not fit, the compactor is never called — no amount of
//! optional-fragment eviction can help, so that failure is reported
//! immediately.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use agent_runtime_core::catalog::{Modality, ResolvedModelProfile};
use agent_runtime_core::content::{Message, Role};
use agent_runtime_core::ids::ToolCallId;
use agent_runtime_core::provider::{
    CacheEndpointIdentity, CacheIdentity, CacheIdentityFragment, CacheIdentityTool,
    ProviderCacheBoundary, ToolSchema, TrailingSystemPlacement,
};
use agent_runtime_registry::{Fingerprint, RegistryRevision};

use crate::budget::{BudgetReport, ContextBudget, ContextError, ContextPolicy};
use crate::cache::{CachePlan, ProviderCacheCapability};
use crate::compaction::{CompactionError, CompactionResult, validate_compacted};
use crate::fragment::{ContextFragment, FragmentContent, FragmentKind};
use crate::image_projection::{ImageProjectionReport, project_fragments};
use crate::plan::{ContextPlan, PlanInputs, PlanSegment};
use crate::sizing::{EstimationConfidence, RequestSizer};

/// Where the compaction author plugs in, without changing
/// [`ContextPlanner::plan`]'s signature. See the module documentation for the
/// exact contract.
pub trait Compactor: Send + Sync + fmt::Debug {
    /// Attempts to bring `fragments` under `budget`, given the report that
    /// explains why they do not currently fit. Returns a replacement
    /// fragment set, or `None` if compaction cannot help (the planner then
    /// fails with the original report).
    fn compact(
        &self,
        fragments: &[ContextFragment],
        report: &BudgetReport,
        budget: &ContextBudget,
    ) -> Result<Option<CompactionResult>, CompactionError>;

    /// Attempts to bring `fragments` under `budget`, measuring candidate sizes
    /// with the planner's exact [`RequestSizer`].
    ///
    /// Defaults to [`Compactor::compact`] so existing implementations keep
    /// working unchanged.
    fn compact_with_sizer(
        &self,
        fragments: &[ContextFragment],
        report: &BudgetReport,
        budget: &ContextBudget,
        _sizer: &dyn RequestSizer,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        self.compact(fragments, report, budget)
    }
}

/// Compiles versioned fragments into one immutable [`ContextPlan`].
///
/// The exclusive source of provider messages, tools, reserves, and counts:
/// nothing reaches a provider request except through the plan this produces.
#[derive(Debug)]
pub struct ContextPlanner<'a> {
    profile: &'a ResolvedModelProfile,
    sizer: &'a dyn RequestSizer,
    policy: ContextPolicy,
    budget: ContextBudget,
    compactor: Option<&'a dyn Compactor>,
    cache_endpoint_identity: Option<CacheEndpointIdentity>,
    cache_session_partition: Option<Fingerprint>,
    trailing_system: TrailingSystemPlacement,
}

impl<'a> ContextPlanner<'a> {
    /// Builds a planner for one execution phase against a frozen model
    /// profile, a request sizer, and a policy.
    pub fn new(
        profile: &'a ResolvedModelProfile,
        sizer: &'a dyn RequestSizer,
        policy: ContextPolicy,
    ) -> Self {
        let budget = ContextBudget::from_limits(&profile.limits, &policy);
        Self {
            profile,
            sizer,
            policy,
            budget,
            compactor: None,
            cache_endpoint_identity: None,
            cache_session_partition: None,
            trailing_system: TrailingSystemPlacement::Hoisted,
        }
    }

    /// Caps input without changing the model profile or output/reasoning reserves.
    pub fn with_input_cap(mut self, hard_tokens: u32) -> Self {
        self.budget.input_budget = self.budget.input_budget.min(hard_tokens);
        self.budget.capability_budget = self.budget.capability_budget.min(self.budget.input_budget);
        self
    }

    /// Attaches the compaction hook. See [`Compactor`] and the module
    /// documentation for the exact contract.
    pub fn with_compactor(mut self, compactor: &'a dyn Compactor) -> Self {
        self.compactor = Some(compactor);
        self
    }

    /// Supplies the host-owned opaque endpoint/partition identity used when
    /// constructing provider cache identities. The endpoint URL, tenant, and
    /// credentials never enter the planner or its events.
    pub fn with_cache_endpoint_identity(mut self, identity: CacheEndpointIdentity) -> Self {
        self.cache_endpoint_identity = Some(identity);
        self
    }

    /// Attaches the host/runtime session partition used for the provider wire
    /// cache key. It is kept separate from endpoint identity so endpoint
    /// changes and session isolation remain independently auditable.
    pub fn with_cache_session_partition(mut self, partition: Fingerprint) -> Self {
        self.cache_session_partition = Some(partition);
        self
    }

    /// Declares where the provider adapter renders a system run that closes
    /// the request. [`ContextPlanner::plan_with_cache`] takes it from the
    /// cache capability's contract instead.
    pub fn with_trailing_system(mut self, placement: TrailingSystemPlacement) -> Self {
        self.trailing_system = placement;
        self
    }

    /// The resolved budget this planner enforces.
    pub fn budget(&self) -> &ContextBudget {
        &self.budget
    }

    /// Plans `fragments` exactly as [`ContextPlanner::plan`] does — the
    /// compaction seam's "invoked at most once, only when optional content
    /// pushed the plan over budget" contract is untouched — then decorates
    /// the result with a [`CachePlan`] computed against `previous` (the
    /// prior turn's cache plan, or `None` for the first turn) and
    /// `capability`, and with `compactor`'s [`crate::compaction::CompactionOutcome`]
    /// when it actually changed something. This is the wiring point task 6.x
    /// adds: [`ContextPlanner::plan`] itself is not modified.
    pub fn plan_with_cache(
        &self,
        fragments: Vec<ContextFragment>,
        compactor: Option<&dyn Compactor>,
        capability: &ProviderCacheCapability,
        previous: Option<&CachePlan>,
    ) -> Result<ContextPlan, ContextError> {
        self.plan_with_cache_and_revisions(
            fragments,
            compactor,
            capability,
            previous,
            PlanInputs::new(),
        )
    }

    /// Plans and attaches the redaction-safe revisions before computing the
    /// exact cache identity. Runtime-owned registry/view/activation changes
    /// are therefore part of identity correlation, not a post-hoc plan
    /// fingerprint decoration.
    pub fn plan_with_cache_and_revisions(
        &self,
        fragments: Vec<ContextFragment>,
        compactor: Option<&dyn Compactor>,
        capability: &ProviderCacheCapability,
        previous: Option<&CachePlan>,
        revisions: PlanInputs,
    ) -> Result<ContextPlan, ContextError> {
        // The normalized contract is authoritative for identity, boundary,
        // and expectation decisions. A manually assembled capability with
        // contradictory legacy fields must not influence any of them.
        let capability = capability.validated_or_none();
        let planner = ContextPlanner {
            profile: self.profile,
            sizer: self.sizer,
            policy: self.policy.clone(),
            budget: self.budget,
            compactor,
            cache_endpoint_identity: self.cache_endpoint_identity.clone(),
            cache_session_partition: self.cache_session_partition.clone(),
            // Marker exactness depends on where the adapter renders a
            // trailing system note, which its contract declares.
            trailing_system: capability.contract.trailing_system,
        };
        let plan = planner
            .plan(fragments)?
            .with_extra_revisions(self.image_window_inputs(revisions));
        let endpoint_missing = capability.contract.behavior.supports_stable_prefix()
            && self.cache_endpoint_identity.is_none();
        let cache_identity = self.cache_identity(&plan, &capability);
        // Constructors for the public identity components remain infallible
        // for compatibility, so the completed identity is the first point
        // where the planner can enforce the persistence/provider boundary.
        // Fail before attaching a cache plan: an invalid identity must not
        // reach a manifest, lifecycle event, or provider adapter.
        cache_identity
            .validate()
            .map_err(ContextError::invalid_cache_identity)?;
        let mut cache_plan = CachePlan::build_with_identity(
            self.profile.fingerprint(),
            cache_identity,
            plan.segments(),
            previous,
            &capability,
        );
        if endpoint_missing {
            // A stable provider identity without the host's endpoint/tenant
            // partition is not safely addressable. Keep local structural
            // reuse, but suppress the provider identity, marker expectation,
            // and future baseline instead of routing through a profile-only
            // fallback.
            cache_plan.suppress_provider_expectation();
        }
        if cache_plan.declared_stable_prefix_len > 0
            && !plan
                .cache_boundary()
                .is_some_and(|boundary| boundary.has_stable_prefix())
        {
            // The authoritative boundary made the structural prefix
            // impossible to mark exactly. Do not turn that structural match
            // into an expected provider read or a false miss for any provider
            // behavior; the request is deliberately unmarked and remains
            // evidence-unknown.
            cache_plan.suppress_provider_expectation();
        }
        Ok(plan.with_cache_plan(cache_plan))
    }

    /// Constructs the one exact, opaque provider identity for a plan. The
    /// profile fallback is used only for an unsupported projection;
    /// supported provider identities are suppressed above when the host has
    /// not supplied an endpoint partition.
    fn cache_identity(
        &self,
        plan: &ContextPlan,
        capability: &ProviderCacheCapability,
    ) -> CacheIdentity {
        self.cache_identity_with_endpoint(
            plan,
            capability,
            self.cache_endpoint_identity.clone().unwrap_or_else(|| {
                CacheEndpointIdentity::from_opaque(
                    self.profile.provider.as_bytes(),
                    RegistryRevision::new("profile-default"),
                )
            }),
        )
    }

    /// Constructs a cache identity using a host-supplied endpoint digest and
    /// revision while retaining the planner's canonical prefix/tool inputs.
    pub fn cache_identity_with_endpoint(
        &self,
        plan: &ContextPlan,
        capability: &ProviderCacheCapability,
        endpoint: CacheEndpointIdentity,
    ) -> CacheIdentity {
        let capability = capability.validated_or_none();
        let stable_tool_count = plan
            .segments()
            .iter()
            .take_while(|segment| segment.cache_class == crate::fragment::CacheClass::Stable)
            .filter(|segment| segment.kind == FragmentKind::ToolSchema)
            .count();
        let mut builder =
            CacheIdentity::builder(
                self.profile.provider.clone(),
                self.profile.model.clone(),
                endpoint.clone(),
                capability.revision.clone(),
                self.profile.fingerprint(),
            )
            .cache_control(capability.contract.behavior.to_prompt_cache_control())
            .stable_prefix(
                plan.segments()
                    .iter()
                    .take_while(|segment| {
                        segment.cache_class == crate::fragment::CacheClass::Stable
                    })
                    .map(|segment| {
                        CacheIdentityFragment::new(
                            segment.fragment.as_str(),
                            segment.content_hash.clone(),
                        )
                    }),
            )
            .tools(plan.tools().iter().take(stable_tool_count).enumerate().map(
                |(ordinal, tool)| {
                    CacheIdentityTool::new(
                        tool.name.clone(),
                        tool.description.as_bytes(),
                        tool.input_schema.to_string().as_bytes(),
                        ordinal as u32,
                    )
                },
            ));
        if let Some(tokenizer) = &self.profile.tokenizer {
            builder = builder.tokenizer_revision(tokenizer.revision.clone());
        }
        if let Some(adapter) = &self.profile.request_adapter {
            builder = builder.request_adapter_revision(adapter.revision.clone());
        }
        let mut registry_snapshot = None;
        let mut scoped_view = None;
        let mut activation = None;
        let mut harness = None;
        let mut hosted_tools = None;
        // Keep a bounded, ordered projection of the committed history that
        // actually belongs to the stable leading prefix. The active
        // Ephemeral tail is intentionally excluded even when it has a
        // `history:<n>` fragment id.
        let history = plan
            .segments()
            .iter()
            .take_while(|segment| segment.cache_class == crate::fragment::CacheClass::Stable)
            .filter(|segment| segment.kind == FragmentKind::History)
            .map(|segment| {
                CacheIdentityFragment::new(segment.fragment.as_str(), segment.content_hash.clone())
            })
            .collect::<Vec<_>>();
        for (name, revision) in plan.plan_inputs().revisions() {
            let fingerprint = agent_runtime_registry::Fingerprint::of(revision);
            match name {
                "registry_snapshot" => registry_snapshot = Some(fingerprint),
                "scoped_view" => scoped_view = Some(fingerprint),
                "activation" => activation = Some(fingerprint),
                "harness_pipeline" => harness = Some(fingerprint),
                "hosted_tools" => hosted_tools = Some(fingerprint),
                _ if name.starts_with("history:") => {}
                _ => {}
            }
        }
        let cache_policy_revision = self
            .profile
            .cache_policy
            .as_ref()
            .map(|component| component.revision.clone())
            .or_else(|| Some(capability.revision.clone()));
        // OpenAI-compatible adapters combine this routing key with the
        // provider's exact prompt-prefix hash. Keep the key stable when only
        // prompt content changes (stable-prefix fragments, tools, or history)
        // so appending a turn does not strand the previous prefix, while
        // partitioning every endpoint/session/model/contract revision that
        // must not share provider state. The complete CacheIdentity remains
        // on the request and in Runtime evidence for exact correlation.
        let mut provider_key_fields = vec![
            format!("provider={}", self.profile.provider),
            format!("model={}", self.profile.model.as_str()),
            format!("profile={}", self.profile.fingerprint().as_str()),
            format!("endpoint_digest={}", endpoint.digest.as_str()),
            format!("endpoint_revision={}", endpoint.revision.as_str()),
            format!(
                "adapter_partition_revision={}",
                capability.revision.as_str()
            ),
            format!(
                "cache_control={:?}",
                capability.contract.behavior.to_prompt_cache_control()
            ),
        ];
        if let Some(partition) = &self.cache_session_partition {
            provider_key_fields.push(format!("session_partition={}", partition.as_str()));
        }
        if let Some(tokenizer) = &self.profile.tokenizer {
            provider_key_fields.push(format!("tokenizer_revision={}", tokenizer.revision));
        }
        if let Some(adapter) = &self.profile.request_adapter {
            provider_key_fields.push(format!("request_adapter_revision={}", adapter.revision));
        }
        if let Some(key_revision) = &capability.contract.key_revision {
            provider_key_fields.push(format!("key_revision={}", key_revision));
        }
        if let Some(resource) = &capability.resource_identity {
            provider_key_fields.push(format!("resource_digest={}", resource.digest.as_str()));
            provider_key_fields.push(format!("resource_revision={}", resource.revision));
        }
        for (name, revision) in [
            ("registry_snapshot", registry_snapshot.as_ref()),
            ("scoped_view", scoped_view.as_ref()),
            ("activation", activation.as_ref()),
            ("harness_pipeline", harness.as_ref()),
        ] {
            if let Some(revision) = revision {
                provider_key_fields.push(format!("{name}={}", revision.as_str()));
            }
        }
        if let Some(revision) = &cache_policy_revision {
            provider_key_fields.push(format!("cache_policy_revision={revision}"));
        }
        let provider_key = agent_runtime_registry::Fingerprint::of_fields(provider_key_fields);
        builder = builder.provider_key(provider_key);
        if let Some(key_revision) = &capability.contract.key_revision {
            builder = builder.breakpoint_revision(key_revision.clone());
        }
        if let Some(resource) = &capability.resource_identity {
            builder = builder.resource(resource.clone());
        }
        builder = builder
            .registry_revisions(registry_snapshot, scoped_view, activation)
            .runtime_revisions(harness, cache_policy_revision)
            .stable_history(history);
        if let Some(hosted_tools) = hosted_tools {
            builder = builder.hosted_tools(hosted_tools);
        }
        builder.build()
    }

    /// Compiles `fragments` into an immutable plan.
    ///
    /// 1. Sorts fragments canonically via [`ContextFragment::sort_key`] —
    ///    deterministic regardless of contribution order.
    /// 2. Validates tool-call/result pairing; an unmatched pair fails with
    ///    [`ContextError::invalid_pairing`].
    /// 3. Projects images for the profile and policy, then merges instruction
    ///    text into leading system messages, wraps other text fragments in
    ///    their own message, and collects tool schemas.
    /// 4. Sizes everything and builds the [`BudgetReport`].
    /// 5. Enforces the capability sub-budget and the overall input budget
    ///    before returning, invoking the attached [`Compactor`] at most once
    ///    when it is optional content that pushed the plan over.
    /// 6. Rejects an [`EstimationConfidence::Estimated`] plan that lands
    ///    within the policy's configured margin of the limit.
    pub fn plan(&self, fragments: Vec<ContextFragment>) -> Result<ContextPlan, ContextError> {
        self.plan_inner(fragments, false, ImageProjectionReport::default())
    }

    fn image_window_inputs(&self, inputs: PlanInputs) -> PlanInputs {
        match self.policy.image_window {
            Some(window) => inputs.with("image_window", window.revision()),
            None => inputs,
        }
    }

    /// Count the next request before any structural fallback, using the same
    /// ordering, validation and media window as the actual planner.
    pub fn input_before_compaction(
        &self,
        mut fragments: Vec<ContextFragment>,
    ) -> Result<u32, ContextError> {
        self.project_for_sizing(&mut fragments)?;
        Ok(BudgetReport::compute(&fragments, self.sizer, &self.budget).total_input_tokens)
    }

    fn project_for_sizing(
        &self,
        fragments: &mut [ContextFragment],
    ) -> Result<ImageProjectionReport, ContextError> {
        validate_unique_fragment_ids(fragments)?;
        fragments.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        validate_pairing(fragments)?;

        // Compaction may introduce new summary content. Project every
        // candidate before sizing; already-created placeholders are text and
        // therefore neither counted again nor assigned a different id.
        crate::audio_projection::project(
            fragments,
            self.profile.input_modalities.contains(&Modality::Audio),
        );
        let projected = project_fragments(
            fragments,
            self.profile.input_modalities.contains(&Modality::Image),
            self.policy.image_window,
        );
        Ok(projected)
    }

    fn plan_inner(
        &self,
        mut fragments: Vec<ContextFragment>,
        compaction_attempted: bool,
        mut image_projection: ImageProjectionReport,
    ) -> Result<ContextPlan, ContextError> {
        let projected = self.project_for_sizing(&mut fragments)?;
        image_projection.text_only = image_projection
            .text_only
            .saturating_add(projected.text_only);
        image_projection.window = image_projection.window.saturating_add(projected.window);

        let report = BudgetReport::compute(&fragments, self.sizer, &self.budget);

        // The capability sub-budget is resolver discipline, not an
        // enforceable limit: it bounds what activation *should* bind, and the
        // resolver charges every candidate against it before binding
        // anything. Overflow here therefore means the resolver's cost
        // estimate and this sizer's count disagreed — worth recording, and
        // `BudgetReport::capability_overflow_tokens` carries it, but not a
        // reason to refuse a plan that fits the model's window with room to
        // spare. Failing it outright killed whole turns over a few percent
        // while the input budget still had most of its space free. What does
        // not fit the input budget is still rejected, immediately below.

        if !report.fits_budget() {
            let required: Vec<ContextFragment> = fragments
                .iter()
                .filter(|fragment| fragment.is_required())
                .cloned()
                .collect();
            let required_report = BudgetReport::compute(&required, self.sizer, &self.budget);
            let recoverable = required_report.fits_budget();

            if recoverable
                && !compaction_attempted
                && let Some(compactor) = self.compactor
            {
                let reduced = compactor
                    .compact_with_sizer(&fragments, &report, &self.budget, self.sizer)
                    .map_err(|err| ContextError::compaction(err.to_string()))?;
                if let Some(result) = reduced {
                    validate_compacted(&fragments, &result.fragments, &result.outcome)
                        .map_err(|error| ContextError::compaction(error.to_string()))?;
                    let mut outcome = result.outcome;
                    let original_tokens = report.total_input_tokens;
                    return self
                        .plan_inner(result.fragments, true, image_projection)
                        .map(|plan| {
                            outcome.reclaimed_tokens =
                                original_tokens.saturating_sub(plan.input_tokens());
                            plan.with_compaction_outcome(outcome)
                        });
                }
            }

            let message = if recoverable {
                format!(
                    "input budget exceeded by {} tokens ({} of {} used); largest \
                     category is `{}` at {} tokens; enable compaction or reduce \
                     optional context",
                    report.overage(),
                    report.total_input_tokens,
                    report.input_budget,
                    report
                        .largest_category()
                        .map_or("none", |c| c.kind.as_str()),
                    report.largest_category().map_or(0, |c| c.tokens),
                )
            } else {
                format!(
                    "required content alone exceeds the input budget by {} tokens \
                     even before compaction ({} of {} used); reduce required \
                     instructions/history or raise the model's input budget",
                    required_report.overage(),
                    required_report.total_input_tokens,
                    required_report.input_budget,
                )
            };
            return Err(ContextError::budget_exceeded(report, message));
        }

        if report.confidence == EstimationConfidence::Estimated
            && let Some(slack) = self.policy.max_estimated_slack
        {
            let headroom = report
                .input_budget
                .saturating_sub(report.total_input_tokens);
            if headroom < slack {
                return Err(ContextError::budget_exceeded(
                    report,
                    format!(
                        "estimated plan is within {headroom} tokens of the input \
                             budget, under the configured {slack}-token confidence \
                             margin; use an exact sizer or raise headroom",
                    ),
                ));
            }
        }

        let (messages, cache_boundary) = merge_into_messages(&fragments, self.trailing_system);
        let tools = collect_tools(&fragments);
        let segments = fragments
            .iter()
            .map(|fragment| PlanSegment {
                fragment: fragment.id.clone(),
                kind: fragment.kind,
                content_hash: fragment.content_hash(),
                wire_hash: fragment.wire_hash(),
                tokens: self.sizer.size_fragment(fragment),
                sensitivity: fragment.sensitivity,
                cache_class: fragment.cache_class,
            })
            .collect();

        let plan = ContextPlan::new(
            messages,
            tools,
            segments,
            report,
            self.profile.fingerprint(),
        )
        .with_cache_boundary(cache_boundary)
        .with_image_projection_report(image_projection)
        .with_extra_revisions(self.image_window_inputs(PlanInputs::new()));
        Ok(plan)
    }
}

fn validate_unique_fragment_ids(fragments: &[ContextFragment]) -> Result<(), ContextError> {
    let mut seen = BTreeSet::new();
    for fragment in fragments {
        if !seen.insert(fragment.id.clone()) {
            return Err(ContextError::duplicate_fragment_id(format!(
                "context fragment id `{}` was contributed more than once",
                fragment.id
            )));
        }
    }
    Ok(())
}

/// Validates that every tool-call/result pairing is complete.
///
/// A [`FragmentKind::ToolResult`] fragment carrying `pairing = Some(id)` is
/// the result; any other fragment carrying the same `pairing` (typically a
/// [`FragmentKind::History`] fragment wrapping the assistant's tool call) is
/// the call it answers. Exactly one of each is required for every id that
/// appears.
pub(crate) fn validate_pairing(fragments: &[ContextFragment]) -> Result<(), ContextError> {
    let mut calls: BTreeMap<ToolCallId, u32> = BTreeMap::new();
    let mut results: BTreeMap<ToolCallId, u32> = BTreeMap::new();
    for fragment in fragments {
        for call_id in fragment.pairing_ids() {
            let counter = if fragment.kind == FragmentKind::ToolResult {
                &mut results
            } else {
                &mut calls
            };
            *counter.entry(call_id).or_insert(0) += 1;
        }
    }

    let mut ids: BTreeSet<ToolCallId> = calls.keys().cloned().collect();
    ids.extend(results.keys().cloned());

    for id in ids {
        let call_count = calls.get(&id).copied().unwrap_or(0);
        let result_count = results.get(&id).copied().unwrap_or(0);
        if call_count != 1 || result_count != 1 {
            return Err(ContextError::invalid_pairing(
                id.clone(),
                format!(
                    "tool call `{id}` has {call_count} call fragment(s) and \
                     {result_count} result fragment(s); exactly one of each is required"
                ),
            ));
        }
    }
    Ok(())
}

/// Merges instruction text into separate stable and changing system blocks,
/// passes message fragments through unchanged, wraps other text fragments in
/// their default role, and derives the count-only provider cache boundary
/// from the same canonical fragment sequence. Keeping the rendering and
/// boundary derivation together prevents a caller from reconstructing a
/// marker position from redacted prompt content.
fn merge_into_messages(
    fragments: &[ContextFragment],
    trailing_system: TrailingSystemPlacement,
) -> (Vec<Message>, ProviderCacheBoundary) {
    let stable_prefix_len = fragments
        .iter()
        .take_while(|fragment| fragment.cache_class == crate::fragment::CacheClass::Stable)
        .count();
    // An adapter that renders system messages in place keeps every one after
    // the first conversation message where it stands, so none of them can
    // reorder ahead of a stable lane.
    let first_conversation = match trailing_system {
        TrailingSystemPlacement::InPlace => first_non_system_index(fragments),
        TrailingSystemPlacement::Hoisted => None,
    };
    let mut last_stable_in_place: Option<usize> = None;
    let mut last_stable_message: Option<usize> = None;
    let mut stable_instruction_parts = Vec::new();
    let mut changing_instruction_parts = Vec::new();
    for (index, fragment) in fragments.iter().enumerate() {
        if !is_instruction_kind(fragment.kind) {
            continue;
        }
        let Some(text) = (match &fragment.content {
            FragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        }) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        if index < stable_prefix_len {
            stable_instruction_parts.push(text);
        } else {
            changing_instruction_parts.push(text);
        }
    }

    let mut messages = Vec::new();
    flush_instructions(&mut messages, &stable_instruction_parts);
    flush_instructions(&mut messages, &changing_instruction_parts);

    let mut stable_tool_count = fragments[..stable_prefix_len]
        .iter()
        .filter(|fragment| matches!(fragment.content, FragmentContent::Tool(_)))
        .count();
    let changing_tool = fragments[stable_prefix_len..]
        .iter()
        .any(|fragment| matches!(fragment.content, FragmentContent::Tool(_)));
    let mut stable_system_block_count = usize::from(!stable_instruction_parts.is_empty());
    let mut stable_message_count = 0usize;
    let mut ephemeral_message_count = 0usize;
    let mut ephemeral_message_open = true;
    let mut changing_system_block = !changing_instruction_parts.is_empty();

    for (index, fragment) in fragments.iter().enumerate() {
        if is_instruction_kind(fragment.kind) {
            continue;
        }
        let stable = index < stable_prefix_len;
        let in_place = first_conversation.is_some_and(|first| index > first);
        let cacheable_conversation = matches!(
            fragment.cache_class,
            crate::fragment::CacheClass::Stable | crate::fragment::CacheClass::Ephemeral
        ) && fragment.position.lane
            == crate::fragment::ContextLane::Conversation;
        match &fragment.content {
            FragmentContent::Message(message) => {
                if in_place && message.role == Role::System {
                    // Rendered where it stands: it cannot move ahead of
                    // stable history and is never marked itself.
                    if stable && !message.joined_text().trim().is_empty() {
                        last_stable_in_place = Some(index);
                    }
                } else if stable {
                    if message.role == Role::System {
                        if !message.joined_text().trim().is_empty() {
                            stable_system_block_count += 1;
                        }
                    } else {
                        stable_message_count += 1;
                        last_stable_message = Some(index);
                        if ephemeral_message_open {
                            ephemeral_message_count += 1;
                        }
                    }
                } else if message.role == Role::System && !message.joined_text().trim().is_empty() {
                    changing_system_block = true;
                } else if message.role != Role::System {
                    if ephemeral_message_open && cacheable_conversation {
                        ephemeral_message_count += 1;
                    } else {
                        ephemeral_message_open = false;
                    }
                }
                messages.push(message.clone());
            }
            FragmentContent::Text(text) => {
                let role = default_role_for(fragment.kind);
                if in_place && role == Role::System {
                    if stable && !text.trim().is_empty() {
                        last_stable_in_place = Some(index);
                    }
                } else if stable && !text.trim().is_empty() {
                    if role == Role::System {
                        stable_system_block_count += 1;
                    } else {
                        stable_message_count += 1;
                        last_stable_message = Some(index);
                        if ephemeral_message_open {
                            ephemeral_message_count += 1;
                        }
                    }
                } else if role == Role::System && !text.trim().is_empty() {
                    changing_system_block = true;
                } else if role != Role::System {
                    if ephemeral_message_open && cacheable_conversation && !text.trim().is_empty() {
                        ephemeral_message_count += 1;
                    } else {
                        ephemeral_message_open = false;
                    }
                }
                messages.push(Message::text(role, text.clone()));
            }
            FragmentContent::Tool(_) => {}
        }
    }

    // Anthropic moves all tools before system and all system blocks before
    // ordinary history (except those its contract renders in place). If that
    // reordering would force any changing item ahead of a nominally stable
    // later lane, no marker can represent the complete CacheIdentity. Fail
    // closed for the whole request rather than marking a smaller prefix while
    // attaching the larger identity. A stable in-place note that no stable
    // message follows would sit inside the identity's prefix past the last
    // marker, so it fails closed too.
    let unmarked_stable_note = last_stable_in_place
        .is_some_and(|note| last_stable_message.is_none_or(|message| note > message));
    let boundary_is_exact = !(changing_system_block && stable_message_count > 0)
        && !(changing_tool && (stable_system_block_count > 0 || stable_message_count > 0))
        && !unmarked_stable_note;
    if !boundary_is_exact {
        stable_tool_count = 0;
        stable_system_block_count = 0;
        stable_message_count = 0;
        ephemeral_message_count = 0;
    }

    // Emit a rolling ephemeral conversation breakpoint once an active turn has
    // grown beyond a single trailing input (for example, after its first tool
    // exchange). Unlike the stable prefix boundary above, this rolling marker
    // is opportunistic and excluded from CacheIdentity, so an ephemeral
    // non-stable system block (such as todos, project context, or a budget
    // notice) does not suppress caching the active conversation loop.
    let rolling_ephemeral = if boundary_is_exact
        && !changing_tool
        && ephemeral_message_count.saturating_sub(stable_message_count) >= 2
    {
        count_as_u32(ephemeral_message_count)
    } else {
        0
    };

    let boundary = ProviderCacheBoundary::new(
        count_as_u32(stable_tool_count),
        count_as_u32(stable_system_block_count),
        count_as_u32(stable_message_count),
    )
    .with_ephemeral_message_count(rolling_ephemeral);
    (messages, boundary)
}

/// The role a fragment renders as, or `None` for instruction and tool
/// fragments (which render elsewhere) and empty system texts (which no
/// adapter renders).
fn rendered_role(fragment: &ContextFragment) -> Option<Role> {
    if is_instruction_kind(fragment.kind) {
        return None;
    }
    match &fragment.content {
        FragmentContent::Tool(_) => None,
        FragmentContent::Message(message) => (message.role != Role::System
            || !message.joined_text().trim().is_empty())
        .then_some(message.role),
        FragmentContent::Text(text) => {
            let role = default_role_for(fragment.kind);
            (role != Role::System || !text.trim().is_empty()).then_some(role)
        }
    }
}

/// The index of the first fragment that renders a non-system message.
fn first_non_system_index(fragments: &[ContextFragment]) -> Option<usize> {
    fragments
        .iter()
        .position(|fragment| rendered_role(fragment).is_some_and(|role| role != Role::System))
}

/// The tail-lane notes in the system run that closes `fragments`, in
/// canonical order: what an in-place adapter renders after the newest
/// message. Empty when the request does not close with a system run after a
/// non-system message or includes other movable material. Required messages
/// anchored in the active conversation (e.g. a child delivery) already stay
/// before the response. The ledger need only repeat the tail after them.
pub fn closing_notes(fragments: &[ContextFragment]) -> Vec<&ContextFragment> {
    let mut ordered: Vec<&ContextFragment> = fragments.iter().collect();
    ordered.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    let mut start = None;
    for (index, fragment) in ordered.iter().enumerate().rev() {
        match rendered_role(fragment) {
            None => {}
            Some(Role::System) => start = Some(index),
            Some(_) => break,
        }
    }
    let Some(start) = start else {
        return Vec::new();
    };
    if !ordered[..start]
        .iter()
        .any(|fragment| rendered_role(fragment).is_some_and(|role| role != Role::System))
    {
        return Vec::new();
    }
    let run: Vec<&ContextFragment> = ordered[start..]
        .iter()
        .copied()
        .filter(|fragment| rendered_role(fragment) == Some(Role::System))
        .skip_while(|fragment| {
            fragment.position.lane == crate::fragment::ContextLane::Conversation
                && fragment.is_required()
                && (fragment.cache_class == crate::fragment::CacheClass::Ephemeral
                    || fragment.kind == FragmentKind::Continuation)
        })
        .collect();
    if run
        .iter()
        .any(|fragment| fragment.position.lane != crate::fragment::ContextLane::TailContext)
    {
        return Vec::new();
    }
    run
}

fn count_as_u32(count: usize) -> u32 {
    count.min(u32::MAX as usize) as u32
}

fn flush_instructions(messages: &mut Vec<Message>, parts: &[&str]) {
    if !parts.is_empty() {
        messages.push(Message::system(parts.join("\n\n")));
    }
}

fn is_instruction_kind(kind: FragmentKind) -> bool {
    matches!(
        kind,
        FragmentKind::SystemInstruction
            | FragmentKind::DeveloperInstruction
            | FragmentKind::AbilityInstruction
    )
}

/// The role a bare text fragment becomes when it is not merged into the
/// leading instruction message: user input is a user message, a tool result
/// is a tool message, and everything else (memory, retrieval, continuation,
/// summary) is treated as host-supplied context on the system role.
fn default_role_for(kind: FragmentKind) -> Role {
    match kind {
        FragmentKind::UserInput => Role::User,
        FragmentKind::ToolResult => Role::Tool,
        _ => Role::System,
    }
}

/// Collects `Tool`-content fragments into the canonical tool list, in sorted
/// order.
fn collect_tools(fragments: &[ContextFragment]) -> Vec<ToolSchema> {
    fragments
        .iter()
        .filter_map(|fragment| match &fragment.content {
            FragmentContent::Tool(schema) => Some(schema.as_ref().clone()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests;
